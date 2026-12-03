//! Ingest throughput (docs/plans/ingest-throughput.md): run time from the file count, deadlines
//! and continuations; the parallel engine's equivalence with the serial one; live runs.

use pigeon_ingest::archive::Limits;
use pigeon_ingest::decide::Head;
use pigeon_ingest::decide::{Reason, Verdict};
use pigeon_ingest::engine::{Clock, Dest, Object, Page, Run, Source, Spool, SpoolFile, run};
use pigeon_ingest::manifest::{
    Checkpoint, DestSpec, JobSpec, ManifestLine, Report, Resume, SourceSpec, checkpoint_key,
};
use pigeon_ingest::metrics::Metrics;
use pigeon_ingest::{Error, blob_key};
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A listing in pages of `page` objects; reads may be delayed to shuffle worker finishing order.
struct MemSource {
    objs: BTreeMap<String, Vec<u8>>,
    page: usize,
    /// Microseconds of delay for a read, from a key's hash.
    jitter_us: u64,
}

/// Sets `flag` once `key` is opened: a stop arriving mid-run.
struct StopAt<'a> {
    inner: &'a MemSource,
    key: String,
    flag: Arc<AtomicBool>,
}

impl Source for StopAt<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if key == self.key {
            self.flag.store(true, Ordering::SeqCst);
        }
        self.inner.open(key)
    }
}

impl Source for MemSource {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let start = token.or(after);
        let all: Vec<Object> = self
            .objs
            .iter()
            .filter(|(k, _)| start.is_none_or(|s| k.as_str() > s))
            .map(|(k, v)| Object {
                key: k.clone(),
                size: v.len() as u64,
                etag: None,
                modified: None,
            })
            .collect();
        let next = (all.len() > self.page).then(|| all[self.page - 1].key.clone());
        Ok(Page {
            objects: all.into_iter().take(self.page).collect(),
            next,
        })
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if self.jitter_us > 0 {
            let h = key
                .bytes()
                .fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
            std::thread::sleep(std::time::Duration::from_micros(h % self.jitter_us));
        }
        self.objs
            .get(key)
            .map(|v| Box::new(Cursor::new(v.clone())) as Box<dyn Read + Send>)
            .ok_or_else(|| Error::Source("no such key".into()))
    }
}

type Stored = (Vec<u8>, Option<String>, Option<String>);

/// R2 in memory: blob writes are create-only, like the managed destination and `If-None-Match`.
#[derive(Default)]
struct MemDest {
    objs: Mutex<HashMap<String, Stored>>,
    blob_puts: AtomicU64,
    heads: AtomicU64,
    head_many: AtomicU64,
    /// Blob keys whose next writes fail, and how many.
    fail_first: Mutex<HashMap<String, u32>>,
    /// Answers every HEAD as absent: another writer stores blobs after the check.
    blind: bool,
    /// Blob writes left in the run's grant, when limited.
    budget: Mutex<Option<u64>>,
    /// Control writes (parts, checkpoints, status, report) that fail next, as a hiccup.
    flaky_control: Mutex<u32>,
}

impl MemDest {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.objs.lock().unwrap().get(key).map(|v| v.0.clone())
    }
    fn lines(&self, run_id: &str) -> Vec<ManifestLine> {
        let prefix = format!("ingest/runs/{run_id}/manifest/");
        let mut keys: Vec<String> = self
            .objs
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.sort();
        keys.iter()
            .flat_map(|k| {
                let body = self.get(k).unwrap();
                String::from_utf8(body)
                    .unwrap()
                    .lines()
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect::<Vec<ManifestLine>>()
            })
            .collect()
    }
    fn part_keys(&self, run_id: &str) -> Vec<String> {
        let prefix = format!("ingest/runs/{run_id}/manifest/");
        let mut keys: Vec<String> = self
            .objs
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.sort();
        keys
    }
}

impl Dest for MemDest {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.heads.fetch_add(1, Ordering::SeqCst);
        if self.blind {
            return Ok(None);
        }
        Ok(self.objs.lock().unwrap().get(key).map(|(b, s, h)| Head {
            size: b.len() as u64,
            sha256: s.clone(),
            blake3: h.clone(),
        }))
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        let mut buf = Vec::new();
        body.read_to_end(&mut buf)
            .map_err(|e| Error::Dest(e.to_string()))?;
        if buf.len() as u64 != size {
            return Err(Error::Dest("wrong length".into()));
        }
        if let Some(left) = self.budget.lock().unwrap().as_mut() {
            if *left == 0 {
                return Err(Error::Exhausted);
            }
            *left -= 1;
        }
        if let Some(left) = self.fail_first.lock().unwrap().get_mut(key)
            && *left > 0
        {
            *left -= 1;
            return Err(Error::Dest("flaky write".into()));
        }
        let mut objs = self.objs.lock().unwrap();
        if objs.contains_key(key) {
            return Err(Error::Exists);
        }
        self.blob_puts.fetch_add(1, Ordering::SeqCst);
        objs.insert(
            key.to_string(),
            (buf, Some(m.sha256.clone()), Some(m.blake3.clone())),
        );
        Ok(())
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.head_many.fetch_add(1, Ordering::SeqCst);
        let heads = self.heads.load(Ordering::SeqCst);
        let out = keys.iter().map(|k| self.head(k)).collect();
        self.heads.store(heads, Ordering::SeqCst);
        out
    }
    fn put_object(&self, key: &str, body: &[u8], _: &str) -> Result<(), Error> {
        {
            let mut left = self.flaky_control.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(Error::Dest("the Data Worker is busy".into()));
            }
        }
        self.objs
            .lock()
            .unwrap()
            .insert(key.to_string(), (body.to_vec(), None, None));
        Ok(())
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.get(key))
    }
}

struct MemSpool;
impl Spool for MemSpool {
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }
    fn free_bytes(&self) -> u64 {
        1 << 30
    }
}

struct Fixed;
impl Clock for Fixed {
    fn now_ms(&self) -> i64 {
        1000
    }
}

fn job(run_id: &str, dry: bool, threads: u32) -> JobSpec {
    JobSpec {
        run: run_id.into(),
        instance: "t".into(),
        source: SourceSpec::S3 {
            account: "acct".into(),
            endpoint: "https://s3.test".into(),
            region: "r".into(),
            bucket: "src".into(),
            prefix: String::new(),
        },
        dest: DestSpec {
            endpoint: "https://r2.test".into(),
            bucket: "dst".into(),
        },
        dry_run: dry,
        keep_archives: true,
        fingerprints: false,
        limits: Limits::default(),
        threads,
        commit: "c".into(),
        max_minutes: None,
        resume: None,
        skip_over: None,
        shard: None,
        only_over: None,
        only_keys: None,
        keys: None,
        revalidate: false,
        transform_links: None,
        reopen_kept_archives: Default::default(),
    }
}

fn go(job: &JobSpec, source: &dyn Source, dest: &MemDest) -> Report {
    go_until(job, source, dest, &AtomicBool::new(false))
}

/// The run's report without its stage timings, which differ between engines (the timing test
/// reads them).
fn go_until(job: &JobSpec, source: &dyn Source, dest: &MemDest, stop: &AtomicBool) -> Report {
    let mut report = run(&Run {
        job,
        source,
        dest,
        spool: &MemSpool,
        clock: &Fixed,
        stop,
        watch: None,
    })
    .unwrap();
    assert!(report.timings.is_some(), "every report has its timings");
    report.timings = None;
    report
}

#[test]
fn ingest_exact_keys_without_listing_and_resume() {
    struct Exact {
        objects: BTreeMap<String, Vec<u8>>,
        heads: Mutex<Vec<String>>,
        gets: Mutex<Vec<String>>,
    }

    impl Source for Exact {
        fn list(&self, _: Option<&str>, _: Option<&str>) -> Result<Page, Error> {
            panic!("an exact-key run must not list")
        }

        fn head_object(&self, key: &str) -> Result<Option<Object>, Error> {
            self.heads.lock().unwrap().push(key.into());
            if key == "c-private-error" {
                return Err(Error::Source(format!("cannot HEAD {key}")));
            }
            Ok(self.objects.get(key).map(|bytes| Object {
                key: key.into(),
                size: bytes.len() as u64,
                etag: None,
                modified: None,
            }))
        }

        fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
            self.gets.lock().unwrap().push(key.into());
            Ok(Box::new(Cursor::new(self.objects[key].clone())))
        }
    }

    for threads in [1, 4] {
        let source = Exact {
            objects: ["a", "d", "unlisted"]
                .map(|key| (key.into(), b"same bytes".to_vec()))
                .into(),
            heads: Mutex::default(),
            gets: Mutex::default(),
        };
        let dest = MemDest::default();
        let mut job = job("exact", false, threads);
        job.keys = Some(
            ["d", "c-private-error", "b-missing", "a"]
                .map(str::to_owned)
                .to_vec(),
        );
        let report = go(&job, &source, &dest);
        assert_eq!(report.state, pigeon_ingest::manifest::RunState::Done);
        assert_eq!(report.counters.failed, 2);
        assert_eq!(report.counters.uploaded, 1);
        assert_eq!(report.counters.duplicates, 1);
        assert_eq!(
            *source.heads.lock().unwrap(),
            ["a", "b-missing", "c-private-error", "d"]
        );
        source.gets.lock().unwrap().sort();
        assert_eq!(*source.gets.lock().unwrap(), ["a", "d"]);
        let lines = dest.lines(&job.run);
        assert_eq!(
            lines
                .iter()
                .map(|l| l.origin.key.as_str())
                .collect::<Vec<_>>(),
            ["a", "b-missing", "c-private-error", "d"]
        );
        assert_eq!(lines[0].sha256, lines[3].sha256);
        assert_ne!(lines[0].id, lines[3].id);
        assert_eq!(report.failures.len(), 2);
        assert!(
            report.failures[0]
                .error
                .as_deref()
                .unwrap()
                .contains("missing")
        );
        assert_eq!(
            report.failures[1].error.as_deref(),
            Some("source: source HEAD failed")
        );

        let checkpoint: Checkpoint =
            serde_json::from_slice(&dest.get(&checkpoint_key(&job.run)).unwrap()).unwrap();
        assert_eq!(checkpoint.after_key.as_deref(), Some("d"));
        source.heads.lock().unwrap().clear();
        source.gets.lock().unwrap().clear();
        go(&job, &source, &dest);
        assert!(source.heads.lock().unwrap().is_empty());
        assert!(source.gets.lock().unwrap().is_empty());
    }
}

fn metrics(b: &[u8]) -> Metrics {
    let mut h = pigeon_ingest::metrics::Hasher::new(false);
    h.update(b);
    h.finish().unwrap()
}

/// Every object R2 holds, sorted, with its bytes and identity.
fn stored(dest: &MemDest, prefix: &str) -> Vec<(String, Stored)> {
    let mut out: Vec<(String, Stored)> = dest
        .objs
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.sort();
    out
}

/// A zip holding `files`.
fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in files {
        w.start_file(*name, SimpleFileOptions::default()).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A source of `n` small files with planted duplicates: runs of identical neighbours (decided
/// in the same batch), repeats far apart, blobs R2 already holds, a conflict, a zip holding a
/// duplicate, an archive left unopened, and a blob whose first upload fails.
fn planted(n: usize) -> (MemSource, MemDest) {
    let mut objs = BTreeMap::new();
    for i in 0..n {
        let body = match i % 10 {
            // Neighbours with the same bytes.
            3 | 4 => format!("pair {}\n", i / 10),
            // The same bytes every 70 objects, across pages and batches.
            7 => format!("far {}\n", i % 70),
            _ => format!("unique {i}\n"),
        };
        objs.insert(format!("o/{i:05}"), body.into_bytes());
    }
    objs.insert("p/known.txt".into(), b"already in r2\n".to_vec());
    objs.insert("p/known-again.txt".into(), b"already in r2\n".to_vec());
    objs.insert("p/conflict.bin".into(), b"conflicting\n".to_vec());
    objs.insert(
        "p/z.zip".into(),
        zip_of(&[("a.txt", b"pair 1\n"), ("b.txt", b"only in the zip\n")]),
    );
    objs.insert("p/flaky-1.txt".into(), b"flaky blob\n".to_vec());
    objs.insert("p/flaky-2.txt".into(), b"flaky blob\n".to_vec());
    objs.insert("p/flaky-3.txt".into(), b"flaky blob\n".to_vec());
    let dest = MemDest::default();
    let known = metrics(b"already in r2\n");
    dest.objs.lock().unwrap().insert(
        blob_key(&known.sha256),
        (
            b"already in r2\n".to_vec(),
            Some(known.sha256.clone()),
            Some(known.blake3.clone()),
        ),
    );
    let conflict = metrics(b"conflicting\n");
    dest.objs.lock().unwrap().insert(
        blob_key(&conflict.sha256),
        (b"something else".to_vec(), Some("0".repeat(64)), None),
    );
    // Four failures exhaust the retries of the first upload; the next sighting succeeds.
    dest.fail_first
        .lock()
        .unwrap()
        .insert(blob_key(&metrics(b"flaky blob\n").sha256), 4);
    (
        MemSource {
            objs,
            page: 97,
            jitter_us: 100,
        },
        dest,
    )
}

/// The serial engine (one thread) and the parallel engine (64 threads, reads finishing in a
/// shuffled order) make identical decisions: the same counters, manifest lines and parts,
/// checkpoint, report and stored blobs, for live and dry runs.
#[test]
fn ingest_parallel_engine_matches_the_serial_engine() {
    for dry in [false, true] {
        // More than one manifest part (5,000 lines each).
        let (source, serial_dest) = planted(5_600);
        let (_, parallel_dest) = planted(5_600);
        let serial = go(&job("run", dry, 1), &source, &serial_dest);
        let parallel = go(&job("run", dry, 64), &source, &parallel_dest);
        assert_eq!(serial, parallel, "dry {dry}");
        assert_eq!(
            serial_dest.lines("run"),
            parallel_dest.lines("run"),
            "dry {dry}"
        );
        assert_eq!(serial_dest.part_keys("run").len(), 2);
        assert_eq!(serial_dest.part_keys("run"), parallel_dest.part_keys("run"));
        assert_eq!(
            serial_dest.get(&checkpoint_key("run")),
            parallel_dest.get(&checkpoint_key("run"))
        );
        assert_eq!(
            stored(&serial_dest, "blobs/"),
            stored(&parallel_dest, "blobs/")
        );
        assert_eq!(
            stored(&serial_dest, "quarantine/"),
            stored(&parallel_dest, "quarantine/")
        );
        // The batched existence check stood in for most single HEADs.
        assert_eq!(serial_dest.head_many.load(Ordering::SeqCst), 0);
        assert!(parallel_dest.head_many.load(Ordering::SeqCst) > 0);
        assert!(
            parallel_dest.heads.load(Ordering::SeqCst) * 4
                < serial_dest.heads.load(Ordering::SeqCst)
        );

        let c = &serial.counters;
        assert_eq!(c.listed, 5_607);
        assert_eq!(c.conflicts, 1);
        assert_eq!(c.archives_opened, 1);
        let lines = serial_dest.lines("run");
        let by_key = |k: &str| {
            lines
                .iter()
                .find(|l| l.origin.key == k && l.member.is_none())
                .unwrap()
                .clone()
        };
        // Neighbours: the first is canonical, the second a duplicate seen in this run.
        let first = by_key("o/00003");
        let second = by_key("o/00004");
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(second.verdict, Verdict::Duplicate);
        assert_eq!(second.reason, Reason::SeenInRun);
        assert_eq!(
            by_key("p/known-again.txt").reason,
            Reason::InR2,
            "already held blobs are duplicates"
        );
        if dry {
            assert_eq!(first.verdict, Verdict::WouldUpload);
            assert_eq!(serial_dest.blob_puts.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(first.verdict, Verdict::Upload);
            // A failed upload is never a duplicate source: the next sighting is canonical.
            assert_eq!(by_key("p/flaky-1.txt").verdict, Verdict::Failed);
            assert_eq!(by_key("p/flaky-2.txt").verdict, Verdict::Upload);
            assert_eq!(by_key("p/flaky-3.txt").verdict, Verdict::Duplicate);
            // Every source object kept its sighting, pointing at the canonical blob.
            assert!(lines.iter().all(|l| l.verdict == Verdict::Failed
                || l.verdict == Verdict::Skipped
                || l.r2_key.is_some()));
            assert_eq!(
                c.uploaded + c.conflicts,
                serial_dest.blob_puts.load(Ordering::SeqCst)
            );
        }
    }
}

/// Two writers of the same blob: one stores it, the other is told it exists, and the engine
/// records that as a duplicate, never an error, on either engine.
#[test]
fn ingest_create_only_race_records_a_duplicate() {
    let dest = Arc::new(MemDest::default());
    let body = b"raced blob\n".to_vec();
    let m = metrics(&body);
    let key = blob_key(&m.sha256);
    let results: Vec<Result<(), Error>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..2)
            .map(|_| {
                let (dest, body, m, key) = (&dest, &body, &m, &key);
                s.spawn(move || {
                    dest.put_blob(key, &mut Cursor::new(body.clone()), body.len() as u64, m)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results.iter().filter(|r| **r == Err(Error::Exists)).count(),
        1
    );
    assert_eq!(dest.blob_puts.load(Ordering::SeqCst), 1);

    // Another writer stores the blob after the existence check (the HEAD says absent): the
    // create-only upload finds it and the line is a duplicate in R2.
    for threads in [1, 64] {
        let mut objs = BTreeMap::new();
        objs.insert("a.txt".to_string(), body.clone());
        objs.insert("b.txt".to_string(), b"fresh\n".to_vec());
        let source = MemSource {
            objs,
            page: 10,
            jitter_us: 0,
        };
        let dest = MemDest {
            blind: true,
            ..MemDest::default()
        };
        dest.objs.lock().unwrap().insert(
            key.clone(),
            (body.clone(), Some(m.sha256.clone()), Some(m.blake3.clone())),
        );
        let report = go(&job("race", false, threads), &source, &dest);
        assert_eq!(report.counters.failed, 0);
        assert_eq!(report.counters.duplicates, 1);
        assert_eq!(report.counters.uploaded, 1);
        let lines = dest.lines("race");
        assert_eq!(lines[0].verdict, Verdict::Duplicate);
        assert_eq!(lines[0].reason, Reason::InR2);
        assert_eq!(lines[0].r2_key.as_deref(), Some(key.as_str()));
    }
}

/// A parallel run stopped mid-way resumes from its checkpoint: every object is decided exactly
/// once across both sessions, none skipped, and only first sightings were copied.
#[test]
fn ingest_parallel_engine_resumes_without_skips_or_repeats() {
    let (source, dest) = planted(1_200);
    let flag = Arc::new(AtomicBool::new(false));
    let stopping = StopAt {
        inner: &source,
        key: "o/00600".into(),
        flag: Arc::clone(&flag),
    };
    let first = go_until(&job("resume", false, 64), &stopping, &dest, &flag);
    assert_eq!(first.state, pigeon_ingest::manifest::RunState::Stopped);
    assert!(first.counters.listed >= 601 && first.counters.listed < 1_207);
    let second = go(&job("resume", false, 64), &source, &dest);
    assert_eq!(second.counters.listed, 1_207);
    let lines = dest.lines("resume");
    let mut keys: Vec<&str> = lines
        .iter()
        .filter(|l| l.member.is_none())
        .map(|l| l.origin.key.as_str())
        .collect();
    let in_order = keys.clone();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), 1_207, "each object once");
    assert_eq!(in_order, keys, "in listing order");
    assert_eq!(
        keys,
        source.objs.keys().map(String::as_str).collect::<Vec<_>>()
    );
    // Each blob was written once: the second session found the first session's blobs in R2.
    let (_, whole_dest) = planted(1_200);
    let whole = go(&job("whole", false, 1), &source, &whole_dest);
    assert_eq!(
        stored(&dest, "blobs/"),
        stored(&whole_dest, "blobs/"),
        "the same blobs as an uninterrupted run"
    );
    assert_eq!(
        dest.blob_puts.load(Ordering::SeqCst),
        whole_dest.blob_puts.load(Ordering::SeqCst)
    );
    assert_eq!(whole.counters.listed, 1_207);
}

/// Run time is the slower of the byte time and the file time; tiny files are file-count-bound,
/// deadlines are 1.5 times the slow time plus 10 minutes within the host's ceiling, and a
/// measured rate is preferred.
#[test]
fn ingest_estimates_from_file_count_and_deadlines() {
    use pigeon_ingest::estimate::{
        Host, Measured, Throughput, ceiling_minutes, deadline_minutes, estimate_run, measure,
        run_minutes, totals,
    };

    // home-a's txt/ prefix: about 471,000 files of about 640 bytes.
    let (bytes, files) = (301_440_000u64, 471_000u64);
    let serial = estimate_run(
        Host::Cloudflare,
        bytes,
        files,
        0.3,
        &Throughput::new(Host::Cloudflare, 1),
    );
    assert_eq!(serial.bound, "files");
    // 471,000 x 70 ms is about 9.2 hours; bytes alone would be seconds.
    assert!(
        serial.hours_high > 9.0 && serial.hours_high < 9.3,
        "{serial:?}"
    );
    assert_eq!(serial.confidence, "high");
    // 1.5 x 549.5 minutes + 10.
    assert_eq!(deadline_minutes(&serial, 24 * 60), 835);

    // The measured 3.5 files a second wins over the default.
    let measured = Throughput {
        measured: Some(Measured {
            run: "20261128-b2-6f65616b335f326c6a3438616d507530".into(),
            files_per_s: 3.5,
            bytes_per_s: 2240.0,
        }),
        ..Throughput::new(Host::Cloudflare, 32)
    };
    let m = estimate_run(Host::Cloudflare, bytes, files, 0.3, &measured);
    assert!(m.hours_high > 37.0 && m.hours_high < 38.0, "{m:?}");
    assert_eq!(
        m.measured_run.as_deref(),
        Some("20261128-b2-6f65616b335f326c6a3438616d507530")
    );
    assert!(m.assumptions.iter().any(|a| a.contains("measured by run")));
    // Clamped to the container's 24 hours; continue covers the rest.
    assert_eq!(
        deadline_minutes(&m, ceiling_minutes(Host::Cloudflare)),
        1440
    );

    // Parallel: 32 in flight at 70 ms is about 457 files a second.
    let p = estimate_run(
        Host::Cloudflare,
        bytes,
        files,
        0.3,
        &Throughput::new(Host::Cloudflare, 32),
    );
    assert!((p.files_per_s - 457.1).abs() < 0.1, "{p:?}");
    assert!(p.hours_high < 0.3);
    // 1.5 x 17 minutes + 10.
    assert_eq!(deadline_minutes(&p, 1440), 36);

    // Large files stay byte-bound; a short run gets at least 15 minutes.
    let big = estimate_run(
        Host::DigitalOcean,
        1_000_000_000,
        10,
        0.3,
        &Throughput::new(Host::DigitalOcean, 1),
    );
    assert_eq!(big.bound, "bytes");
    assert_eq!(deadline_minutes(&big, 1440), 15);
    // 360 GB at 100 MB/s is an hour: 1.5 x 60 + 10.
    let hour = estimate_run(
        Host::Scaleway,
        360_000_000_000,
        1000,
        0.3,
        &Throughput::new(Host::Scaleway, 1),
    );
    assert_eq!(deadline_minutes(&hour, 1440), 100);
    // DigitalOcean's max_minutes overrides the computed default, within 10 to 1440.
    assert_eq!(run_minutes(Host::DigitalOcean, &hour, Some(45)), Ok(45));
    assert_eq!(run_minutes(Host::DigitalOcean, &hour, None), Ok(100));
    assert!(run_minutes(Host::DigitalOcean, &hour, Some(5)).is_err());
    assert!(run_minutes(Host::DigitalOcean, &hour, Some(1441)).is_err());

    // `objects` and `size_bytes`: the declared totals win; without `objects` the count is
    // extrapolated from the sample, and small extrapolated objects are low confidence.
    assert_eq!(
        totals(1000, 640_000, true, Some(bytes), Some(files)),
        (bytes, files, false)
    );
    let (b, o, extrapolated) = totals(1000, 640_000, true, Some(bytes), None);
    assert_eq!((b, o, extrapolated), (bytes, 471_000, true));
    let low = estimate_run(
        Host::Scaleway,
        b,
        o,
        0.3,
        &Throughput {
            extrapolated,
            ..Throughput::new(Host::Scaleway, 1)
        },
    );
    assert_eq!(low.confidence, "low");
    assert!(low.assumptions.iter().any(|a| a.contains("Pass `objects`")));
    // A fully listed page needs nothing declared; a declared size below the sample is raised.
    assert_eq!(totals(10, 5000, false, None, None), (5000, 10, false));
    assert_eq!(totals(10, 5000, false, Some(10), None), (5000, 10, false));
    // A named Scaleway or Spaces connection honours size_bytes like every other source (it
    // used to keep only the first page).
    assert_eq!(
        totals(1000, 1_000_000, true, Some(10_000_000), None),
        (10_000_000, 10_000, true)
    );

    // A measured rate needs at least 100 objects over a minute.
    assert!(measure("r", 99, 1, 600_000).is_none());
    assert!(measure("r", 1000, 1, 59_000).is_none());
    let rate = measure("r", 1260, 806_400, 360_000).unwrap();
    assert!((rate.files_per_s - 3.5).abs() < 1e-9);
}

/// A plan's measured rate comes only from a run that stands for a full one: a failed-only
/// pick-up (which lists the whole source to read a few files), a dry run stopped early and a
/// tiny run are ignored, and a large run is used; of several, the fastest.
#[test]
fn ingest_measures_rates_only_from_representative_runs() {
    use pigeon_capabilities::ingest::throughput::rate_of;
    use pigeon_ingest::estimate::{Measured, best};

    let report = |state: &str, dry: bool, listed: u64, bytes: u64, minutes: i64| {
        let secs = (minutes * 60) as f64;
        serde_json::to_vec(&serde_json::json!({
            "run": "r", "state": state, "dry_run": dry,
            "counters": {"listed": listed, "bytes_read": bytes},
            "started_ms": 0, "finished_ms": minutes * 60_000,
            "files_per_s": listed as f64 / secs, "bytes_per_s": bytes as f64 / secs,
        }))
        .unwrap()
    };
    let plain = serde_json::to_vec(&job("r", false, 32)).unwrap();

    // 2026-11-29: a 118-file failed-only pick-up that spent ~40 minutes re-listing 530k keys.
    let mut pickup = job("r", false, 32);
    pickup.only_keys = Some((0..118).map(|i| format!("k{i:04}")).collect());
    pickup.resume = Some(pigeon_ingest::manifest::fenced("earlier"));
    let pickup = serde_json::to_vec(&pickup).unwrap();
    let small = report("done", false, 118, 1_400_000_000, 40);
    assert_eq!(rate_of("r", Some(&pickup), Some(&small), None), None);
    // A pick-up by size is a pick-up too, however large.
    let mut over = job("r", false, 32);
    over.only_over = Some(1 << 30);
    let over = serde_json::to_vec(&over).unwrap();
    let big = report("done", false, 50_000, 900_000_000_000, 120);
    assert_eq!(rate_of("r", Some(&over), Some(&big), None), None);
    // A 5-file run is no measure even when it is not a pick-up, nor a dry run stopped early.
    let five = report("done", false, 5, 10_000, 2);
    assert_eq!(rate_of("r", Some(&plain), Some(&five), None), None);
    let stopped = report("stopped", true, 20_000, 0, 5);
    assert_eq!(rate_of("r", Some(&plain), Some(&stopped), None), None);
    // Nor a run with no report whose status shows a handful read.
    let status = serde_json::to_vec(&serde_json::json!({
        "run": "r", "state": "running", "dry_run": false,
        "counters": {"listed": 300, "bytes_read": 1_000_000},
        "started_ms": 0, "updated_ms": 3_600_000,
    }))
    .unwrap();
    assert_eq!(rate_of("r", Some(&plain), None, Some(&status)), None);

    // A large run is used: the Scaleway-on-Container dry run, 529,953 objects in 44 minutes.
    let large = report("done", true, 529_953, 0, 44);
    let m = rate_of("r", Some(&plain), Some(&large), None).unwrap();
    assert!((m.files_per_s - 529_953.0 / 2640.0).abs() < 1e-6);
    // So is a large live run that stopped at its deadline, measured by bytes alone.
    let deadline = report("stopped", false, 2_000, 211_000_000_000, 600);
    assert!(rate_of("r", Some(&plain), Some(&deadline), None).is_some());
    // A continuation counts only its own session: 9,000 new objects of tiny files after a
    // checkpoint of 500,000 is not enough.
    let mut cont = job("r", false, 32);
    let mut checkpoint = pigeon_ingest::manifest::Checkpoint {
        after_key: Some("k".into()),
        ..Default::default()
    };
    checkpoint.counters.listed = 500_000;
    cont.resume = Some(pigeon_ingest::manifest::Resume {
        run: "earlier".into(),
        checkpoint,
    });
    let cont = serde_json::to_vec(&cont).unwrap();
    let status = serde_json::to_vec(&serde_json::json!({
        "run": "r", "state": "stopped", "dry_run": false,
        "counters": {"listed": 509_000, "bytes_read": 9_000_000},
        "started_ms": 0, "updated_ms": 600_000,
    }))
    .unwrap();
    assert_eq!(rate_of("r", Some(&cont), None, Some(&status)), None);

    // Of several representative runs, the fastest sets the plan.
    let rate = |run: &str, fps: f64| Measured {
        run: run.into(),
        files_per_s: fps,
        bytes_per_s: 0.0,
    };
    assert_eq!(
        best([rate("a", 150.0), rate("b", 200.0), rate("c", 90.0)]).map(|m| m.run),
        Some("b".to_string())
    );
    assert_eq!(best(Vec::new()), None);
}

/// The runner stops itself shortly before its approved time ends.
#[test]
fn ingest_runner_stops_before_its_deadline() {
    let mut j = job("r", true, 1);
    assert_eq!(j.stop_at_ms(0), None);
    j.max_minutes = Some(60);
    assert_eq!(j.stop_at_ms(1000), Some(1000 + 55 * 60_000));
    j.max_minutes = Some(20);
    assert_eq!(j.stop_at_ms(0), Some(18 * 60_000));
    // Older jobs (no max_minutes, no resume) keep their exact JSON, so their approvals hold.
    let text = serde_json::to_string(&job("r", true, 1)).unwrap();
    assert!(!text.contains("max_minutes") && !text.contains("resume"));
}

/// A continuation starts from the continued run's checkpoint: nothing at or before its key is
/// read again, its counters carry on, and its own manifest starts at part 0.
#[test]
fn ingest_continues_from_another_runs_checkpoint() {
    let mut objs = BTreeMap::new();
    for i in 0..30u32 {
        objs.insert(format!("k/{i:03}"), format!("file {i}\n").into_bytes());
    }
    let source = MemSource {
        objs,
        page: 7,
        jitter_us: 0,
    };
    let whole = MemDest::default();
    let full = go(&job("whole", false, 1), &source, &whole);
    assert_eq!(full.counters.listed, 30);

    // The first run stopped after k/011 (12 objects).
    let first = MemDest::default();
    let partial = MemSource {
        objs: source
            .objs
            .iter()
            .take(12)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        page: 7,
        jitter_us: 0,
    };
    let stopped = go(&job("first", false, 1), &partial, &first);
    let cp: Checkpoint =
        serde_json::from_slice(&first.get(&checkpoint_key("first")).unwrap()).unwrap();
    assert_eq!(cp.after_key.as_deref(), Some("k/011"));
    assert_eq!(cp.counters, stopped.counters);

    let mut next = job("second", false, 1);
    next.resume = Some(Resume {
        run: "first".into(),
        checkpoint: cp,
    });
    let cont = go(&next, &source, &first);
    assert_eq!(cont.continues.as_deref(), Some("first"));
    assert_eq!(cont.counters.listed, 30);
    assert_eq!(cont.counters.uploaded, 30);
    let lines = first.lines("second");
    assert_eq!(lines.len(), 18);
    assert_eq!(lines[0].origin.key, "k/012");
    assert_eq!(
        first.part_keys("second")[0],
        "ingest/runs/second/manifest/00000000.jsonl"
    );
    // Every object was copied exactly once across both runs.
    assert_eq!(first.blob_puts.load(Ordering::SeqCst), 30);
    // The continuation's own checkpoint wins over the carried one on a restart.
    let again = go(&next, &source, &first);
    assert_eq!(again.counters.listed, 30);
    assert_eq!(first.lines("second").len(), 18);
}

/// The Data Worker's batched existence check stays inside the run's grant: 1 to 500 distinct
/// payload keys of this run, nothing else.
#[test]
fn ingest_head_many_stays_inside_the_grant() {
    use pigeon_ingest::managed_destination::{HEAD_MANY, HeadMany, head_many_keys};
    use pigeon_ingest::manifest::quarantine_key;
    let sha = |i: usize| format!("{i:064x}");
    let batch = |keys: Vec<String>| HeadMany { keys };
    assert!(head_many_keys(
        "run",
        &batch(vec![blob_key(&sha(1)), quarantine_key("run", &sha(2))])
    ));
    assert!(head_many_keys(
        "run",
        &batch((0..HEAD_MANY).map(|i| blob_key(&sha(i))).collect())
    ));
    assert!(!head_many_keys(
        "run",
        &batch((0..=HEAD_MANY).map(|i| blob_key(&sha(i))).collect())
    ));
    assert!(!head_many_keys("run", &batch(Vec::new())));
    assert!(!head_many_keys(
        "run",
        &batch(vec![blob_key(&sha(1)), blob_key(&sha(1))])
    ));
    assert!(!head_many_keys(
        "run",
        &batch(vec![quarantine_key("other", &sha(2))])
    ));
    assert!(!head_many_keys("run", &batch(vec![checkpoint_key("run")])));
    // The body is a strict shape.
    assert!(serde_json::from_str::<HeadMany>(r#"{"keys":[],"more":1}"#).is_err());
}

/// The one live guard for every host: dry runs always; live runs across many pages when the
/// whole size is declared and within the cap; objects over 16 MiB through multipart when the
/// Data Worker has it, else skipped and listed.
#[test]
fn ingest_live_guard_allows_runs_beyond_one_page() {
    use pigeon_ingest::immutable_multipart::MAX_BYTES;
    use pigeon_ingest::managed_destination::{LIVE_CAP_BYTES, MAX_BLOB, live_guard};
    let gb = 1_000_000_000u64;
    // A dry run is never limited.
    let dry = live_guard(true, true, None, 0, 100 * MAX_BLOB, false, 1).unwrap();
    assert_eq!(dry.skip_over, None);
    // A live run over many pages needs the declared size, and stays within the cap.
    assert!(live_guard(false, true, None, gb, 10, false, LIVE_CAP_BYTES).is_err());
    let many = live_guard(false, true, Some(5 * gb), gb, 10, false, LIVE_CAP_BYTES).unwrap();
    assert_eq!(many.skip_over, Some(MAX_BLOB));
    assert!(many.notes.iter().any(|n| n.contains("skipped and listed")));
    let over = live_guard(false, true, Some(11 * gb), gb, 10, true, LIVE_CAP_BYTES);
    assert!(over.unwrap_err().contains("max_live_bytes"));
    // The person raises the cap in the approved plan.
    assert!(live_guard(false, true, Some(11 * gb), gb, 10, true, 20 * gb).is_ok());
    // With multipart configured, large objects are written.
    let big = live_guard(false, false, None, gb, 2 * MAX_BLOB, true, LIVE_CAP_BYTES).unwrap();
    assert_eq!(big.skip_over, Some(MAX_BYTES));
    // A fully listed page needs nothing declared.
    assert!(live_guard(false, false, None, gb, 10, false, LIVE_CAP_BYTES).is_ok());
}

/// Objects larger than the run takes are not read: skipped, flagged `too_large` and listed in
/// the report, identically on both engines.
#[test]
fn ingest_skips_and_lists_objects_too_large_for_the_run() {
    use pigeon_ingest::archive::Flag;
    let mut objs = BTreeMap::new();
    for i in 0..40u32 {
        let size = if i % 9 == 0 { 300 } else { 20 };
        objs.insert(format!("k/{i:03}"), vec![b'a' + (i % 26) as u8; size]);
    }
    let source = MemSource {
        objs,
        page: 8,
        jitter_us: 50,
    };
    let mut reports = Vec::new();
    for threads in [1, 64] {
        let dest = MemDest::default();
        let mut j = job("big", false, threads);
        j.skip_over = Some(100);
        let report = go(&j, &source, &dest);
        assert_eq!(report.counters.skipped, 5);
        assert_eq!(report.too_large.len(), 5);
        assert!(
            report
                .too_large
                .iter()
                .all(|l| l.flags == vec![Flag::TooLarge] && l.sha256.is_empty())
        );
        assert_eq!(report.counters.listed, 40);
        reports.push((report, dest.lines("big")));
    }
    assert_eq!(reports[0], reports[1]);
}

/// docs/plans/multipart-enable.md, slice c: a run that skipped objects as too large is picked
/// up by one that takes exactly those (`only_over` behind a fenced resume), on both engines;
/// a runner that ignores `only_over` resumes after every key and does nothing.
#[test]
fn ingest_picks_up_exactly_the_too_large_objects() {
    use pigeon_capabilities::ingest::throughput::too_large_of;
    use pigeon_ingest::manifest::{FENCE, fenced, is_fenced};
    use serde_json::{Value, json};
    let mut objs = BTreeMap::new();
    for i in 0..40u32 {
        let size = if i % 9 == 0 { 300 + i as usize } else { 20 };
        objs.insert(format!("k/{i:03}"), vec![b'a' + (i % 26) as u8; size]);
    }
    let source = MemSource {
        objs,
        page: 8,
        jitter_us: 50,
    };
    for threads in [1, 64] {
        let dest = MemDest::default();
        let mut first = job("skipping", false, threads);
        first.skip_over = Some(100);
        let skipped = go(&first, &source, &dest);
        let mut wanted: Vec<String> = skipped
            .too_large
            .iter()
            .map(|l| l.origin.key.clone())
            .collect();
        wanted.sort();
        assert_eq!(wanted.len(), 5);

        // The pick-up: from the start, only objects over the skipped size.
        let mut pick = job("pickup", false, threads);
        pick.only_over = Some(100);
        pick.resume = Some(fenced("skipping"));
        assert!(is_fenced(pick.resume.as_ref().unwrap()));
        let picked = go(&pick, &source, &dest);
        assert_eq!(picked.counters.listed, 5);
        assert!(picked.too_large.is_empty());
        let mut got: Vec<String> = dest
            .lines("pickup")
            .iter()
            .map(|l| l.origin.key.clone())
            .collect();
        got.sort();
        got.dedup();
        assert_eq!(got, wanted);

        // An older runner reads the same job without `only_over`: it lists nothing.
        let mut old = pick.clone();
        old.run = "old-runner".into();
        old.only_over = None;
        let none = go(&old, &source, &MemDest::default());
        assert_eq!(none.counters.listed, 0);
        assert!(source.objs.keys().all(|k| k.as_str() < FENCE));
    }

    // What the plan reads from the prior run: its threshold and count, live runs only.
    let mut prior = job("prior", false, 1);
    prior.skip_over = Some(16 << 20);
    let report = json!({
        "flags": [["too_large", 262], ["duplicate", 3]],
        "too_large": [{"origin": {"listed_size": 20_000_000}}, {"origin": {"listed_size": 30_000_000}}],
    });
    let found = too_large_of(&prior, &report, "t").unwrap();
    assert_eq!((found.over, found.count, found.listed), (16 << 20, 262, 2));
    assert_eq!(found.listed_bytes, 50_000_000);
    assert!(too_large_of(&prior, &report, "other").is_err());
    assert!(too_large_of(&prior, &Value::Null, "t").is_err());
    assert!(too_large_of(&prior, &json!({"flags": [], "too_large": []}), "t").is_err());
    let mut dry = prior.clone();
    dry.dry_run = true;
    assert!(too_large_of(&dry, &report, "t").is_err());
    prior.skip_over = None;
    assert!(too_large_of(&prior, &report, "t").is_err());
}

/// A spent write grant stops the run before the object that found it, so a continuation with a
/// new grant finishes the rest: every object exactly once, none lost.
#[test]
fn ingest_spent_grant_stops_cleanly_for_a_continuation() {
    for threads in [1, 64] {
        let (source, dest) = planted(400);
        *dest.budget.lock().unwrap() = Some(100);
        let first = go(&job("spent", false, threads), &source, &dest);
        assert_eq!(first.state, pigeon_ingest::manifest::RunState::Stopped);
        assert!(first.budget_spent);
        assert_eq!(first.counters.failed, 0, "nothing is failed for the budget");
        let cp: Checkpoint =
            serde_json::from_slice(&dest.get(&checkpoint_key("spent")).unwrap()).unwrap();
        let after = cp.after_key.clone().unwrap();
        assert_eq!(cp.counters.listed, first.counters.listed);
        // A continuation with a new grant.
        *dest.budget.lock().unwrap() = None;
        let mut next = job("spent-2", false, threads);
        next.resume = Some(Resume {
            run: "spent".into(),
            checkpoint: cp,
        });
        let second = go(&next, &source, &dest);
        assert_eq!(second.counters.listed, 407);
        let mut keys: Vec<String> = dest
            .lines("spent")
            .into_iter()
            .chain(dest.lines("spent-2"))
            .filter(|l| l.member.is_none())
            .map(|l| l.origin.key)
            .collect();
        assert!(keys.iter().any(|k| *k > after));
        let n = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), n, "no object twice");
        assert_eq!(n, 407, "no object lost");
    }
}

// ---- the D1 index (docs/plans/ingest-index-dry-run.md) ----

/// The lite store's D1 with the index migration applied, in memory.
fn index_db() -> rusqlite::Connection {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let m = pigeon_ingest::datastore::MIGRATIONS
        .iter()
        .find(|m| m.id == pigeon_ingest::datastore::INDEX_MIGRATION)
        .unwrap();
    db.execute(pigeon_ingest::datastore::MIGRATIONS_TABLE, [])
        .unwrap();
    for s in pigeon_ingest::datastore::migration_statements(m, "now") {
        sql_run(&db, &s);
    }
    db
}

fn sql_params(s: &pigeon_ingest::index::Statement) -> Vec<rusqlite::types::Value> {
    use serde_json::Value;
    s.params
        .iter()
        .map(|v| match v {
            Value::Null => rusqlite::types::Value::Null,
            Value::Number(n) if n.is_i64() => rusqlite::types::Value::Integer(n.as_i64().unwrap()),
            Value::Number(n) => rusqlite::types::Value::Real(n.as_f64().unwrap()),
            Value::String(t) => rusqlite::types::Value::Text(t.clone()),
            other => rusqlite::types::Value::Text(other.to_string()),
        })
        .collect()
}

fn sql_run(db: &rusqlite::Connection, s: &pigeon_ingest::index::Statement) {
    assert!(
        s.params.len() <= pigeon_ingest::index::MAX_PARAMS,
        "{}",
        s.sql
    );
    db.execute(&s.sql, rusqlite::params_from_iter(sql_params(s)))
        .unwrap_or_else(|e| panic!("{e}: {}", s.sql));
}

/// The rows of a query as JSON objects, as D1 answers them.
fn sql_rows(
    db: &rusqlite::Connection,
    s: &pigeon_ingest::index::Statement,
) -> Vec<serde_json::Value> {
    use rusqlite::types::ValueRef;
    let mut q = db.prepare(&s.sql).unwrap();
    let names: Vec<String> = q.column_names().iter().map(|n| n.to_string()).collect();
    q.query_map(rusqlite::params_from_iter(sql_params(s)), |r| {
        let mut row = serde_json::Map::new();
        for (i, n) in names.iter().enumerate() {
            let v = match r.get_ref(i)? {
                ValueRef::Null => serde_json::Value::Null,
                ValueRef::Integer(n) => serde_json::json!(n),
                ValueRef::Real(f) => serde_json::json!(f),
                ValueRef::Text(t) => serde_json::json!(String::from_utf8_lossy(t)),
                ValueRef::Blob(_) => serde_json::Value::Null,
            };
            row.insert(n.clone(), v);
        }
        Ok(serde_json::Value::Object(row))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn sql_count(db: &rusqlite::Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Applies every manifest part of `run_id` in `dest` to `db`, as the data Worker does, with
/// `dry_run` from the grant; `legacy` rewrites the statements for the old unprefixed tables.
fn index_run(db: &rusqlite::Connection, dest: &MemDest, run_id: &str, dry_run: bool, legacy: bool) {
    for key in dest.part_keys(run_id) {
        let text = String::from_utf8(dest.get(&key).unwrap()).unwrap();
        let lines: Vec<ManifestLine> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        for mut s in pigeon_ingest::index::apply_part(&key, &lines, dry_run, 5) {
            if legacy {
                s.sql = s.sql.replace("index_", "");
            }
            sql_run(db, &s);
        }
    }
}

/// A dry run indexes nothing as stored (nor its sightings); a live run indexes exactly the blobs
/// R2 holds, and a sighting for every source object, duplicates included, each pointing at a
/// blob the index holds.
#[test]
fn ingest_index_holds_only_blobs_r2_stores() {
    let db = index_db();
    let (source, dry_dest) = planted(300);
    go(&job("dry", true, 8), &source, &dry_dest);
    assert!(
        dry_dest
            .lines("dry")
            .iter()
            .any(|l| l.verdict == Verdict::Duplicate && l.reason == Reason::SeenInRun)
    );
    index_run(&db, &dry_dest, "dry", true, false);
    assert_eq!(sql_count(&db, "SELECT count(*) FROM index_blobs"), 0);
    assert_eq!(sql_count(&db, "SELECT count(*) FROM index_sightings"), 0);
    assert_eq!(
        sql_count(&db, "SELECT count(*) FROM index_applied"),
        dry_dest.part_keys("dry").len() as i64
    );

    let (source, live_dest) = planted(300);
    go(&job("live", false, 8), &source, &live_dest);
    // Twice: applying is idempotent; and the dry run again after it changes nothing.
    for _ in 0..2 {
        index_run(&db, &live_dest, "live", false, false);
        index_run(&db, &dry_dest, "dry", true, false);
    }
    let lines = live_dest.lines("live");
    assert_eq!(
        sql_count(&db, "SELECT count(*) FROM index_sightings"),
        lines.len() as i64
    );
    assert_eq!(
        sql_count(
            &db,
            "SELECT count(*) FROM index_sightings WHERE run <> 'live'"
        ),
        0
    );
    let blobs = sql_rows(
        &db,
        &pigeon_ingest::index::Statement {
            sql: "SELECT sha256, r2_key, size FROM index_blobs".into(),
            params: Vec::new(),
        },
    );
    let mut want: Vec<String> = lines
        .iter()
        .filter(|l| pigeon_ingest::index::proves_stored(l))
        .map(|l| l.sha256.clone())
        .collect();
    want.sort();
    want.dedup();
    assert_eq!(blobs.len(), want.len());
    for row in &blobs {
        let sha = row["sha256"].as_str().unwrap();
        let head = live_dest
            .head(row["r2_key"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(head.sha256.as_deref(), Some(sha));
        assert_eq!(Some(head.size), row["size"].as_u64());
    }
    // Every duplicate's sighting points at an indexed blob; a conflict's blob is not indexed.
    assert_eq!(
        sql_count(
            &db,
            "SELECT count(*) FROM index_sightings s WHERE s.decision = 'duplicate' AND NOT EXISTS \
             (SELECT 1 FROM index_blobs b WHERE b.sha256 = s.sha256)"
        ),
        0
    );
    assert!(
        sql_count(
            &db,
            "SELECT count(*) FROM index_sightings WHERE decision = 'duplicate'"
        ) > 0
    );
    let conflict = metrics(b"conflicting\n").sha256;
    assert_eq!(
        sql_count(
            &db,
            &format!("SELECT count(*) FROM index_blobs WHERE sha256 = '{conflict}'")
        ),
        0
    );
    // The flaky blob: its first sighting failed, the next stored it, so it is indexed.
    let flaky = metrics(b"flaky blob\n").sha256;
    assert_eq!(
        sql_count(
            &db,
            &format!("SELECT count(*) FROM index_blobs WHERE sha256 = '{flaky}'")
        ),
        1
    );
}

/// The repair of an index the old code made (it applied dry runs as live): on the lite tables
/// and the old unprefixed ones, the dry runs' rows go, a blob a later live run stored is
/// re-marked with that run, a blob R2 holds is kept, and only rows R2 has no object for are
/// deleted. Running it again changes nothing.
#[test]
fn ingest_index_cleanup_removes_dry_run_rows_and_keeps_real_ones() {
    use pigeon_ingest::index::{Statement, Tables, cleanup, cleanup_candidates};
    for legacy in [false, true] {
        let (t, db) = if legacy {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            for s in pigeon_ingest::index::schema_statements() {
                db.execute(&s.sql.replace("index_", ""), []).unwrap();
            }
            (Tables::LEGACY, db)
        } else {
            (Tables::LITE, index_db())
        };
        let (source, dest) = planted(300);
        go(&job("dry1", true, 8), &source, &dest);
        // The old behaviour: a dry run's part applied as if live.
        index_run(&db, &dest, "dry1", false, legacy);
        let blobs_of = |db: &rusqlite::Connection| -> Vec<(String, String)> {
            let mut out: Vec<(String, String)> = sql_rows(
                db,
                &Statement {
                    sql: format!("SELECT sha256, first_run FROM {}", t.blobs),
                    params: Vec::new(),
                },
            )
            .iter()
            .map(|r| {
                (
                    r["sha256"].as_str().unwrap().to_string(),
                    r["first_run"].as_str().unwrap().to_string(),
                )
            })
            .collect();
            out.sort();
            out
        };
        // pair 1: a later live run stores it; pair 2: R2 got it otherwise (unindexed);
        // pair 3: never stored. All three were dry-run "duplicates" (seen in run).
        let (pair1, pair2, pair3) = (
            metrics(b"pair 1\n"),
            metrics(b"pair 2\n"),
            metrics(b"pair 3\n"),
        );
        let bad = blobs_of(&db);
        for m in [&pair1, &pair2, &pair3] {
            assert!(bad.contains(&(m.sha256.clone(), "dry1".into())));
        }
        let live = MemSource {
            objs: BTreeMap::from([("l/a".to_string(), b"pair 1\n".to_vec())]),
            page: 10,
            jitter_us: 0,
        };
        go(&job("live1", false, 2), &live, &dest);
        index_run(&db, &dest, "live1", false, legacy);
        dest.objs.lock().unwrap().insert(
            blob_key(&pair2.sha256),
            (
                b"pair 2\n".to_vec(),
                Some(pair2.sha256.clone()),
                Some(pair2.blake3.clone()),
            ),
        );

        let mut first = Vec::new();
        for round in 0..2 {
            let absent: Vec<String> = sql_rows(&db, &cleanup_candidates(&t))
                .iter()
                .filter(|r| dest.head(r["r2_key"].as_str().unwrap()).unwrap().is_none())
                .map(|r| r["sha256"].as_str().unwrap().to_string())
                .collect();
            for s in cleanup(&t, &["dry1".to_string()], &absent) {
                sql_run(&db, &s);
            }
            if round == 0 {
                first = blobs_of(&db);
            }
        }
        let after = blobs_of(&db);
        assert_eq!(first, after, "idempotent");
        assert!(
            after.contains(&(pair1.sha256.clone(), "live1".into())),
            "legacy {legacy}"
        );
        assert!(after.iter().any(|(sha, _)| sha == &pair2.sha256));
        assert!(!after.iter().any(|(sha, _)| sha == &pair3.sha256));
        // What is left is in R2; no row whose blob R2 holds was deleted.
        for (sha, _) in &after {
            assert!(dest.head(&blob_key(sha)).unwrap().is_some());
        }
        for (sha, _) in &bad {
            if dest.head(&blob_key(sha)).unwrap().is_some() {
                assert!(after.iter().any(|(s, _)| s == sha));
            }
        }
        assert_eq!(
            sql_count(
                &db,
                &format!("SELECT count(*) FROM {} WHERE run = 'dry1'", t.sightings)
            ),
            0
        );
        assert_eq!(
            sql_count(
                &db,
                &format!("SELECT count(*) FROM {} WHERE run = 'dry1'", t.hints)
            ),
            0
        );
        assert!(sql_count(&db, &format!("SELECT count(*) FROM {}", t.sightings)) > 0);
    }
}

/// `head-many` from D1 first, R2 for the misses, answers exactly what R2 alone answers, for
/// blobs a live run stored, blobs only a dry run saw, a blob R2 holds unindexed, an absent one
/// and a quarantine key; and before the migration (no index) it is R2 alone.
#[test]
fn ingest_head_many_from_the_index_matches_r2() {
    use pigeon_ingest::managed_destination::{
        index_misses, indexable_sha, known_heads, merge_heads,
    };
    let db = index_db();
    let (source, dest) = planted(300);
    go(&job("live", false, 8), &source, &dest);
    index_run(&db, &dest, "live", false, false);
    let (dry_source, _) = planted(50);
    let mut dry_objs = dry_source.objs.clone();
    dry_objs.insert("d/new.txt".into(), b"seen only by a dry run\n".to_vec());
    dry_objs.insert(
        "d/new-again.txt".into(),
        b"seen only by a dry run\n".to_vec(),
    );
    let dry_source = MemSource {
        objs: dry_objs,
        page: 97,
        jitter_us: 0,
    };
    go(&job("dry", true, 4), &dry_source, &dest);
    index_run(&db, &dest, "dry", true, false);
    let unindexed = metrics(b"stored by another writer\n");
    dest.objs.lock().unwrap().insert(
        blob_key(&unindexed.sha256),
        (
            b"stored by another writer\n".to_vec(),
            Some(unindexed.sha256.clone()),
            Some(unindexed.blake3.clone()),
        ),
    );

    let mut keys: Vec<String> = dest
        .lines("live")
        .iter()
        .chain(dest.lines("dry").iter())
        .filter(|l| !l.sha256.is_empty())
        .map(|l| blob_key(&l.sha256))
        .collect();
    keys.push(blob_key(&unindexed.sha256));
    keys.push(blob_key(&"ab".repeat(32)));
    let conflict = metrics(b"conflicting\n").sha256;
    keys.push(pigeon_ingest::manifest::quarantine_key("live", &conflict));
    let mut seen = std::collections::HashSet::new();
    keys.retain(|k| seen.insert(k.clone()));

    let r2_only: Vec<Option<Head>> = keys.iter().map(|k| dest.head(k).unwrap()).collect();
    for indexed in [true, false] {
        let known = if indexed {
            let shas: Vec<String> = keys
                .iter()
                .filter_map(|k| indexable_sha(k).map(str::to_string))
                .collect();
            let rows: Vec<serde_json::Value> = pigeon_ingest::index::known_blobs(&shas)
                .iter()
                .flat_map(|s| sql_rows(&db, s))
                .collect();
            known_heads(&rows)
        } else {
            HashMap::new()
        };
        let misses = index_misses(&keys, &known);
        if indexed {
            assert!(misses.len() * 2 < keys.len(), "D1 answered most");
        } else {
            assert_eq!(misses.len(), keys.len());
        }
        let heads = misses.iter().map(|k| dest.head(k).unwrap()).collect();
        assert_eq!(merge_heads(&keys, &known, heads), Some(r2_only.clone()));
    }
    // The dry run's own blob is absent in both.
    let dry_only = blob_key(&metrics(b"seen only by a dry run\n").sha256);
    let at = keys.iter().position(|k| *k == dry_only).unwrap();
    assert_eq!(r2_only[at], None);
    // A wrong-length miss list is refused.
    assert_eq!(merge_heads(&keys, &HashMap::new(), Vec::new()), None);
}

// ---- docs/plans/ingest-bytes.md: stage timings, memory staging, sharded runs ----

/// A monotonic clock that moves 100 µs each time it is read; the wall clock stays fixed, so
/// manifests are the same as under [`Fixed`].
#[derive(Default)]
struct Ticking(AtomicU64);
impl Clock for Ticking {
    fn now_ms(&self) -> i64 {
        1000
    }
    fn now_us(&self) -> u64 {
        self.0.fetch_add(100, Ordering::SeqCst)
    }
}

/// A spool in memory with a chosen memory limit and budget and free space.
struct SizedSpool {
    limit: u64,
    budget: u64,
    free: u64,
}
impl Spool for SizedSpool {
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }
    fn free_bytes(&self) -> u64 {
        self.free
    }
    fn memory_limit(&self) -> u64 {
        self.limit
    }
    fn memory_budget(&self) -> u64 {
        self.budget
    }
}

fn go_with(job: &JobSpec, source: &dyn Source, dest: &MemDest, spool: &dyn Spool) -> Report {
    run(&Run {
        job,
        source,
        dest,
        spool,
        clock: &Ticking::default(),
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap()
}

/// Every stage is counted: each object read is opened, read and hashed once with its bytes,
/// each upload is timed with the bytes it sent, existence checks, listing pages and control
/// writes are counted, and `status.json` carries the same timings as the report.
#[test]
fn ingest_stage_timings_are_counted() {
    for threads in [1, 64] {
        let (source, dest) = planted(1_200);
        let spool = SizedSpool {
            limit: 8,
            budget: u64::MAX,
            free: 1 << 30,
        };
        let report = go_with(&job("timed", false, threads), &source, &dest, &spool);
        let t = report.timings.clone().expect("timings");
        let c = &report.counters;
        assert_eq!(t.threads, threads);
        assert!(t.elapsed_ms > 0, "{t:?}");
        // Every listed object was read: none is too large here.
        assert_eq!(t.source_open.count, c.listed, "threads {threads}");
        assert_eq!(t.source_read.count, c.listed);
        assert_eq!(t.source_read.bytes, c.bytes_read);
        assert_eq!(t.hash.bytes, c.bytes_read);
        assert!(t.hash.count >= c.listed);
        // Files over the 8-byte memory limit went to the spool, the rest stayed in memory.
        assert!(t.spool_write.count > 0 && t.spool_write.count < c.listed);
        // Uploads: one per stored blob plus the retried failures, with the bytes sent.
        let puts = dest.blob_puts.load(Ordering::SeqCst);
        assert!(t.upload.count >= puts);
        assert!(t.upload.bytes >= c.uploaded_bytes);
        assert!(t.lookup.count > 0);
        assert_eq!(t.list.count, (c.listed as usize).div_ceil(97) as u64);
        assert!(t.control.count >= 3 && t.control.bytes > 0);
        for stage in [&t.source_open, &t.source_read, &t.hash, &t.upload, &t.list] {
            assert!(stage.ms > 0 || stage.count == 0, "{t:?}");
        }
        assert!(t.source_open.p50_ms.is_some() && t.upload.p95_ms.is_some());
        assert!(!t.bottleneck.is_empty());
        assert!(t.worker_busy_share > 0.0);
        let status: pigeon_ingest::manifest::Status = serde_json::from_slice(
            &dest
                .get(&pigeon_ingest::manifest::status_key("timed"))
                .unwrap(),
        )
        .unwrap();
        let st = status.timings.expect("status timings");
        assert_eq!(st.source_open.count, t.source_open.count);
        // Serialised, the timings round-trip; an older report without them still reads.
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["timings"]["upload"]["ms"].is_u64());
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("timings");
        let back: Report = serde_json::from_value(old).unwrap();
        assert!(back.timings.is_none());
    }
}

/// The bytes stored are the same whichever holds a file between reading and writing: memory
/// (up to the limit, within the budget), a spool file, or neither (hashed while streaming and
/// read again to copy). Manifests, counters and blobs are identical on both engines.
#[test]
fn ingest_memory_staging_stores_what_the_spool_path_stores() {
    let mut objs = BTreeMap::new();
    // Small enough for the smoke suite's time limit (hashing is slow unoptimised); one in
    // eight is over the 1 MiB default.
    for i in 0..40u32 {
        let size = [5usize, 900, 70_000, 5, 900, 70_000, 5, 1_050_000][(i % 8) as usize];
        let body: Vec<u8> = (0..size)
            .map(|j| (j as u32).wrapping_mul(31).wrapping_add(i % 37) as u8)
            .collect();
        objs.insert(format!("m/{i:04}"), body);
    }
    let source = MemSource {
        objs,
        page: 20,
        jitter_us: 30,
    };
    let spools = [
        // Everything through spool files.
        SizedSpool {
            limit: 0,
            budget: u64::MAX,
            free: 1 << 30,
        },
        // Everything up to 16 MiB in memory.
        SizedSpool {
            limit: 16 << 20,
            budget: u64::MAX,
            free: 1 << 30,
        },
        // In memory until a small budget is held, then spool files.
        SizedSpool {
            limit: 16 << 20,
            budget: 1_000_000,
            free: 1 << 30,
        },
        // No room at all: hashed while streaming, read again and verified to copy.
        SizedSpool {
            limit: 0,
            budget: 0,
            free: 0,
        },
    ];
    let mut outcomes = Vec::new();
    for (i, spool) in spools.iter().enumerate() {
        for threads in [1, 16] {
            let dest = MemDest::default();
            let mut report = go_with(&job("mem", false, threads), &source, &dest, spool);
            let t = report.timings.take().unwrap();
            match i {
                0 => assert_eq!(t.spool_write.count, report.counters.listed),
                1 => assert_eq!(t.spool_write.count, 0),
                2 => assert!(t.spool_write.count > 0 && t.spool_write.count < 40),
                _ => assert_eq!(t.spool_write.count, 0),
            }
            let mut lines = dest.lines("mem");
            if i == 3 {
                // The only difference: those lines say the file was too big to spool.
                for l in &mut lines {
                    l.flags
                        .retain(|f| *f != pigeon_ingest::archive::Flag::OverSpool);
                }
                report.flags.clear();
            }
            outcomes.push((report, lines, stored(&dest, "blobs/")));
        }
    }
    for o in &outcomes[1..] {
        assert_eq!(o.0.counters, outcomes[0].0.counters);
        assert_eq!(o.1, outcomes[0].1);
        assert_eq!(o.2, outcomes[0].2);
    }
    assert_eq!(outcomes[0].2.len(), 40);
}

/// A measured run of large objects sets the byte rate, so a byte-heavy bucket is no longer
/// estimated at the default; before any measurement Cloudflare assumes 20-50 MB/s.
#[test]
fn ingest_estimate_uses_a_measured_byte_rate() {
    use pigeon_ingest::estimate::{Host, Measured, Throughput, estimate_run};
    // The home-a bucket: 211.4 GB in 145,991 files.
    let (bytes, files) = (211_400_000_000u64, 145_991u64);
    let live = Throughput {
        measured: Some(Measured {
            run: "20261128-b2-53426b6b6f3575734248697746656444".into(),
            files_per_s: 21.0,
            bytes_per_s: 6.6e6,
        }),
        ..Throughput::new(Host::Cloudflare, 64)
    };
    let e = estimate_run(Host::Cloudflare, bytes, files, 0.3, &live);
    assert_eq!(e.bound, "bytes");
    // 211.4 GB at 6.6 MB/s is about 8.9 hours.
    assert!(e.hours_high > 8.8 && e.hours_high < 9.0, "{e:?}");
    assert!(
        e.assumptions[0].contains("(measured)"),
        "{:?}",
        e.assumptions
    );
    // A measured run of tiny files says nothing about bytes: the default byte rate stays.
    let small = Throughput {
        measured: Some(Measured {
            run: "small".into(),
            files_per_s: 36.0,
            bytes_per_s: 1.4e6,
        }),
        ..Throughput::new(Host::Cloudflare, 64)
    };
    let s = estimate_run(Host::Cloudflare, bytes, files, 0.3, &small);
    assert!(!s.assumptions[0].contains("(measured)"));
    // 211.4 GB at 20 MB/s is about 2.9 hours, over the files' 1.1 hours.
    assert_eq!(s.bound, "bytes");
    assert!(s.hours_high > 2.9 && s.hours_high < 3.0, "{s:?}");
    // Eight shards: each takes an eighth of the time; the host cost is their total.
    let mut sharded = e.clone();
    pigeon_ingest::estimate::split(&mut sharded, 8);
    assert_eq!(sharded.shards, 8);
    assert!((sharded.hours_high * 8.0 - e.hours_high).abs() < 1e-9);
    assert_eq!(sharded.host_usd, e.host_usd);
    assert_eq!(sharded.total_usd, e.total_usd);
    assert!(
        sharded
            .assumptions
            .iter()
            .any(|a| a.starts_with("8 shards"))
    );
    let mut single = e.clone();
    pigeon_ingest::estimate::split(&mut single, 1);
    assert_eq!(single, e);
    assert!(serde_json::to_value(&e).unwrap().get("shards").is_none());
}

/// `get_many` batches are bounded so the request stays under the Data Worker's request limit,
/// and an older Data Worker's reading of the operation fails (it answers 400), never succeeds.
#[test]
fn ingest_source_signs_downloads_in_bounded_batches() {
    use pigeon_ingest::source_credentials::{
        GET_MANY, GET_MANY_KEY_BYTES, REQUEST_MAX, Read as SourceRead, valid_batch,
    };
    let keys: Vec<String> = (0..GET_MANY).map(|i| format!("k/{i}")).collect();
    assert!(valid_batch(&keys));
    assert!(!valid_batch(&[]));
    assert!(!valid_batch(&[String::new()]));
    let mut more = keys.clone();
    more.push("k/extra".into());
    assert!(!valid_batch(&more));
    let long = vec!["x".repeat(1000); 25];
    assert!(!valid_batch(&long));
    let widest: Vec<String> = vec!["x".repeat(GET_MANY_KEY_BYTES / GET_MANY); GET_MANY];
    assert!(valid_batch(&widest));
    let body = serde_json::to_vec(&SourceRead::GetMany { keys: widest }).unwrap();
    assert!(body.len() < REQUEST_MAX, "{}", body.len());
    // The operation an older Worker parses has no `get_many`.
    #[derive(serde::Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    #[allow(dead_code)]
    enum Older {
        List {
            after: Option<String>,
            cursor: Option<String>,
        },
        Get {
            key: String,
        },
    }
    let batch = serde_json::to_vec(&SourceRead::GetMany { keys }).unwrap();
    assert!(serde_json::from_slice::<Older>(&batch).is_err());
    let single = serde_json::to_vec(&SourceRead::Get { key: "k/1".into() }).unwrap();
    assert!(serde_json::from_slice::<Older>(&single).is_ok());
}

/// Every key belongs to exactly one shard, for every shard count, and shards are balanced.
#[test]
fn ingest_shard_partition_covers_every_key_once() {
    use pigeon_ingest::shard::{MAX_SHARDS, jobs, run_id, shard_of, takes, valid};
    let keys: Vec<String> = (0..20_000)
        .map(|i| format!("photos/{}/{i:06}.jpg", i % 13))
        .collect();
    for count in 1..=MAX_SHARDS {
        let parent = job("20261128-b2-0123456789abcdef0123456789abcdef", false, 64);
        let shards = jobs(&parent, count);
        assert_eq!(shards.len(), count as usize);
        let mut per = vec![0usize; count as usize];
        for key in &keys {
            let takers: Vec<u32> = shards
                .iter()
                .filter(|j| takes(j, key))
                .map(|j| j.shard.as_ref().map_or(0, |s| s.index))
                .collect();
            assert_eq!(takers.len(), 1, "{key} in {count} shards");
            assert_eq!(takers[0], shard_of(key, count));
            per[takers[0] as usize] += 1;
        }
        let even = keys.len() / count as usize;
        assert!(per.iter().all(|n| n.abs_diff(even) * 10 < even), "{per:?}");
        if count > 1 {
            for (i, j) in shards.iter().enumerate() {
                assert_eq!(j.run, run_id(&parent.run, i as u32));
                assert!(pigeon_ingest::container_job::valid_run(&j.run));
                let s = j.shard.as_ref().unwrap();
                assert_eq!(
                    (s.index, s.count, s.parent.as_str()),
                    (i as u32, count, parent.run.as_str())
                );
                // The shard is in the job, so it is in the approval digest and job.json.
                let back: JobSpec =
                    serde_json::from_str(&serde_json::to_string(j).unwrap()).unwrap();
                assert_eq!(&back, j);
            }
        } else {
            assert_eq!(shards[0], parent);
        }
        assert!(valid(&parent.run, count));
    }
    assert!(!valid("r", 0) && !valid("r", MAX_SHARDS + 1));
    assert!(!valid(&"a".repeat(89), 2));
    // An unsharded job's JSON has no shard field: older approvals keep their digests.
    let plain = serde_json::to_value(job("plain", false, 1)).unwrap();
    assert!(plain.get("shard").is_none());
}

/// Each shard's grant gets the floor of the approved budget over the shard count: the shares
/// never add up to more than the approved cap, and lose less than one unit per shard.
#[test]
fn ingest_shard_budget_split_never_exceeds_the_approved_cap() {
    use pigeon_ingest::managed_destination::run_budget;
    use pigeon_ingest::shard::{MAX_SHARDS, share};
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..5_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let total = x % 1_000_000_000_000_000;
        for count in 1..=MAX_SHARDS {
            let each = share(total, count);
            let sum = each * u64::from(count);
            assert!(sum <= total, "{total} over {count}");
            assert!(total - sum < u64::from(count));
        }
    }
    // The approved grant of the home-a bucket, split over 8 shards.
    let (bytes, objects) = run_budget(211_400_000_000, 145_991, false);
    for count in [2, 4, 8] {
        assert!(share(bytes, count) * u64::from(count) <= bytes);
        assert!(share(objects, count) * u64::from(count) <= objects);
        // Each shard's share still covers its part of the source with the grant's headroom.
        assert!(share(bytes, count) >= 211_400_000_000 / u64::from(count));
    }
}

/// The stored blobs and every sighting of a sharded run are those of a serial run. What may
/// differ is which sighting of a blob seen in two shards is the upload, and whether a later
/// sighting's reason is `seen_in_run` or `in_r2`; each stored blob still has exactly one upload.
#[test]
fn ingest_sharded_run_stores_what_a_serial_run_stores() {
    use pigeon_ingest::manifest::RunState;
    use pigeon_ingest::shard::{combined_report, jobs};
    use std::collections::BTreeSet;
    let (source, serial_dest) = planted(3_000);
    let (_, sharded_dest) = planted(3_000);
    // The flaky blob's failures land on whichever shard tries first; leave them out here.
    serial_dest.fail_first.lock().unwrap().clear();
    sharded_dest.fail_first.lock().unwrap().clear();
    let serial = go(&job("whole", false, 1), &source, &serial_dest);
    let parent = job("sharded", false, 16);
    let shards = jobs(&parent, 4);
    let reports: Vec<Report> = std::thread::scope(|s| {
        let hs: Vec<_> = shards
            .iter()
            .map(|j| {
                let (source, dest) = (&source, &sharded_dest);
                s.spawn(move || go(j, source, dest))
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(reports.iter().all(|r| r.state == RunState::Done));
    let all = combined_report("sharded", &reports);
    assert_eq!(all.state, RunState::Done);
    assert_eq!(all.counters.listed, serial.counters.listed);
    assert_eq!(all.counters.files, serial.counters.files);
    assert_eq!(all.counters.members, serial.counters.members);
    assert_eq!(all.counters.bytes_read, serial.counters.bytes_read);
    assert_eq!(all.counters.conflicts, serial.counters.conflicts);
    assert_eq!(all.counters.failed, 0);
    assert_eq!(
        all.counters.uploaded + all.counters.duplicates,
        serial.counters.uploaded + serial.counters.duplicates
    );
    // The same blobs, byte for byte.
    assert_eq!(
        stored(&sharded_dest, "blobs/"),
        stored(&serial_dest, "blobs/")
    );
    // The same sightings: every object and member once, with its hash and where its bytes are.
    type Sighting = (String, Option<String>, String, Option<String>, bool);
    let sightings = |lines: Vec<ManifestLine>| -> BTreeSet<Sighting> {
        lines
            .into_iter()
            .map(|l| {
                let conflict = l.verdict == Verdict::Conflict;
                (
                    l.origin.key,
                    l.member.map(|m| m.path),
                    l.sha256,
                    // A conflict's quarantine key names its run; compare blob keys only.
                    l.r2_key.filter(|_| !conflict),
                    conflict,
                )
            })
            .collect()
    };
    let serial_lines = serial_dest.lines("whole");
    let mut sharded_lines = Vec::new();
    for j in &shards {
        sharded_lines.extend(sharded_dest.lines(&j.run));
    }
    assert_eq!(sharded_lines.len(), serial_lines.len());
    assert_eq!(
        sightings(sharded_lines.clone()),
        sightings(serial_lines.clone())
    );
    // Exactly one upload per blob this run stored, in both.
    let uploads = |lines: &[ManifestLine]| {
        let mut n: BTreeMap<String, usize> = BTreeMap::new();
        for l in lines.iter().filter(|l| l.verdict == Verdict::Upload) {
            *n.entry(l.sha256.clone()).or_default() += 1;
        }
        n
    };
    let (a, b) = (uploads(&serial_lines), uploads(&sharded_lines));
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    assert!(b.values().all(|n| *n == 1));
    // Blobs held before the run are duplicates in both. Serially the second sighting is
    // `seen_in_run`; in another shard it is `in_r2`: the reason may differ, never the verdict.
    for key in ["p/known.txt", "p/known-again.txt"] {
        let of = |lines: &[ManifestLine]| {
            lines
                .iter()
                .find(|l| l.origin.key == key)
                .map(|l| (l.verdict, l.reason))
                .unwrap()
        };
        let (a, b) = (of(&serial_lines), of(&sharded_lines));
        assert_eq!((a.0, b.0), (Verdict::Duplicate, Verdict::Duplicate));
        assert!(matches!(b.1, Reason::InR2 | Reason::SeenInRun));
    }
}

/// A stopped shard is continued on its own: the continuation keeps the shard, starts from its
/// checkpoint, and every key of that shard is decided exactly once across both runs.
#[test]
fn ingest_shard_continues_on_its_own() {
    use pigeon_ingest::manifest::RunState;
    use pigeon_ingest::shard::{jobs, shard_of};
    let (source, dest) = planted(1_500);
    let shards = jobs(&job("parent", false, 32), 3);
    let mine: Vec<&String> = source.objs.keys().filter(|k| shard_of(k, 3) == 1).collect();
    let stop_key = mine[mine.len() / 2].clone();
    let flag = Arc::new(AtomicBool::new(false));
    let stopping = StopAt {
        inner: &source,
        key: stop_key,
        flag: Arc::clone(&flag),
    };
    let first = go_until(&shards[1], &stopping, &dest, &flag);
    assert_eq!(first.state, RunState::Stopped);
    assert!(first.counters.listed < mine.len() as u64);
    let cp: Checkpoint =
        serde_json::from_slice(&dest.get(&checkpoint_key(&shards[1].run)).unwrap()).unwrap();
    // The continuation: a new run id, the same shard, the shard's checkpoint.
    let mut next = shards[1].clone();
    next.run = "parent-s1-continued".into();
    next.resume = Some(Resume {
        run: shards[1].run.clone(),
        checkpoint: cp,
    });
    let cont = go(&next, &source, &dest);
    assert_eq!(cont.state, RunState::Done);
    assert_eq!(cont.counters.listed, mine.len() as u64);
    let mut keys: Vec<String> = dest
        .lines(&shards[1].run)
        .into_iter()
        .chain(dest.lines("parent-s1-continued"))
        .filter(|l| l.member.is_none())
        .map(|l| l.origin.key)
        .collect();
    let in_order = keys.clone();
    keys.sort();
    keys.dedup();
    assert_eq!(in_order, keys, "each key once, in order");
    assert_eq!(keys.iter().collect::<Vec<_>>(), mine);
    // The other shards' keys were not touched.
    assert!(keys.iter().all(|k| shard_of(k, 3) == 1));
}

/// The shards' statuses and terminal records combine into the parent's: counters add up, the
/// state is running while any shard runs, and the worst outcome wins.
#[test]
fn ingest_shard_status_and_terminal_combine() {
    use pigeon_ingest::container_job::{Outcome, Terminal};
    use pigeon_ingest::manifest::{Counters, RunState, Status};
    use pigeon_ingest::shard::{combined_state, combined_status, combined_terminal};
    let counters = |n: u64| Counters {
        listed: n,
        bytes_read: n * 10,
        uploaded: n / 2,
        ..Counters::default()
    };
    let status = |state, n, started, updated| Status {
        run: "r-s0".into(),
        state,
        dry_run: false,
        counters: counters(n),
        started_ms: started,
        updated_ms: updated,
        read_rate: 5.0,
        eta_s: None,
        last_error: None,
        timings: None,
        activity: None,
        log: Vec::new(),
    };
    let all = combined_status(
        "r",
        &[
            status(RunState::Done, 10, 100, 900),
            status(RunState::Running, 20, 50, 800),
        ],
    );
    assert_eq!(all.run, "r");
    assert_eq!(all.state, RunState::Running);
    assert_eq!(
        all.counters,
        pigeon_ingest::shard::add_counters(&[&counters(10), &counters(20)])
    );
    assert_eq!((all.started_ms, all.updated_ms), (50, 900));
    assert_eq!(all.read_rate, 10.0);
    assert_eq!(
        combined_state(&[RunState::Done, RunState::Stopped]),
        RunState::Stopped
    );
    assert_eq!(
        combined_state(&[RunState::Stopped, RunState::Failed]),
        RunState::Failed
    );
    assert_eq!(
        combined_state(&[RunState::Done, RunState::Done]),
        RunState::Done
    );
    let terminal = |outcome, n, s, f| Terminal {
        run: "r-s1".into(),
        started_ms: s,
        finished_ms: f,
        outcome,
        counters: counters(n),
        last_error: None,
        log: Vec::new(),
    };
    let t = combined_terminal(
        "r",
        &[
            terminal(Outcome::Succeeded, 4, 10, 50),
            terminal(Outcome::TimedOut, 6, 5, 70),
        ],
    )
    .unwrap();
    assert_eq!(t.run, "r");
    assert_eq!(t.outcome, Outcome::TimedOut);
    assert_eq!((t.started_ms, t.finished_ms), (5, 70));
    assert_eq!(t.counters.listed, 10);
    assert!(combined_terminal("r", &[]).is_none());
}

/// A clock that counts the pauses it is asked for, instead of sleeping.
#[derive(Default)]
struct Pausing(AtomicU64);
impl Clock for Pausing {
    fn now_ms(&self) -> i64 {
        1000
    }
    fn pause(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

/// A Data Worker hiccup on control writes (here the first eight: status, part, checkpoint and
/// status again) no longer ends the run: control writes wait and try again for about a minute.
/// A failure longer than that still ends it, with a `failed` status once the writes recover.
#[test]
fn ingest_control_writes_ride_out_a_hiccup() {
    for threads in [1, 16] {
        let (source, dest) = planted(800);
        *dest.flaky_control.lock().unwrap() = 8;
        let clock = Pausing::default();
        let report = run(&Run {
            job: &job("hiccup", false, threads),
            source: &source,
            dest: &dest,
            spool: &MemSpool,
            clock: &clock,
            stop: &AtomicBool::new(false),
            watch: None,
        })
        .expect("the run outlives the hiccup");
        assert_eq!(report.state, pigeon_ingest::manifest::RunState::Done);
        assert_eq!(report.counters.listed, 807);
        assert!(
            clock.0.load(Ordering::SeqCst) >= 500,
            "it waited before trying again"
        );
        assert!(
            dest.get(&pigeon_ingest::manifest::report_key("hiccup"))
                .is_some()
        );

        // Longer than every pause: the run fails rather than run on unrecorded.
        let (source, dest) = planted(50);
        *dest.flaky_control.lock().unwrap() = 1_000;
        let failed = run(&Run {
            job: &job("down", false, threads),
            source: &source,
            dest: &dest,
            spool: &MemSpool,
            clock: &Pausing::default(),
            stop: &AtomicBool::new(false),
            watch: None,
        });
        assert!(failed.is_err());
    }
}

/// A stop records the finished watermark at once (a checkpoint and a `stopped` status), so a
/// host that kills the container soon after SIGTERM still leaves a run to continue.
#[test]
fn ingest_stop_records_a_checkpoint_at_once() {
    use pigeon_ingest::manifest::{RunState, Status, status_key};
    let (source, dest) = planted(1_200);
    let flag = Arc::new(AtomicBool::new(false));
    let stopping = StopAt {
        inner: &source,
        key: "o/00700".into(),
        flag: Arc::clone(&flag),
    };
    let report = go_until(&job("stop-now", false, 32), &stopping, &dest, &flag);
    assert_eq!(report.state, RunState::Stopped);
    let status: Status =
        serde_json::from_slice(&dest.get(&status_key("stop-now")).unwrap()).unwrap();
    assert_eq!(status.state, RunState::Stopped);
    let cp: Checkpoint =
        serde_json::from_slice(&dest.get(&checkpoint_key("stop-now")).unwrap()).unwrap();
    assert_eq!(cp.counters, report.counters);
    // The early checkpoint closed a part: more parts than lines alone would make, all in order.
    let lines = dest.lines("stop-now");
    assert_eq!(
        lines.len() as u64,
        report.counters.files + report.counters.members
    );
    assert!(dest.part_keys("stop-now").len() >= 2);
}

// ---- picking up failed files and skipping unchanged ones (docs/plans/ingest-retry.md) ----

/// The still-failed keys of `runs` (oldest first) in `dest`, as the plan reads them from the
/// runs' manifest parts.
fn failed_of(dest: &MemDest, runs: &[&str]) -> BTreeMap<String, u64> {
    let mut tally = pigeon_ingest::pickup::Failed::new();
    for run in runs {
        for key in dest.part_keys(run) {
            tally.part(&String::from_utf8(dest.get(&key).unwrap()).unwrap());
        }
        tally.end_run();
    }
    tally.keys().clone()
}

/// Makes the uploads of the blob of `body` fail for the next `n` tries.
fn fail_blob(dest: &MemDest, body: &[u8], n: u32) {
    dest.fail_first
        .lock()
        .unwrap()
        .insert(blob_key(&metrics(body).sha256), n);
}

fn numbered(n: u32, page: usize) -> MemSource {
    let mut objs = BTreeMap::new();
    for i in 0..n {
        objs.insert(format!("k/{i:03}"), format!("file {i}\n").into_bytes());
    }
    MemSource {
        objs,
        page,
        jitter_us: 50,
    }
}

/// `only: "failed"` reads a chain of runs back: a key failed in an earlier run and taken
/// without failure by a later one is not picked up; one that failed again is. The pick-up
/// (fenced, so an older runner does nothing) takes exactly those keys, serially and in parallel.
#[test]
fn ingest_failed_pickup_takes_exactly_the_failed_keys_of_a_chain() {
    use pigeon_ingest::manifest::fenced;
    for threads in [1, 64] {
        let source = numbered(40, 6);
        let dest = MemDest::default();
        // Run A ends after its first 20 keys; k/003 and k/007 fail (four tries each).
        let partial = MemSource {
            objs: source
                .objs
                .iter()
                .take(20)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            page: 6,
            jitter_us: 50,
        };
        fail_blob(&dest, b"file 3\n", 4);
        fail_blob(&dest, b"file 7\n", 4);
        let a = go(&job("a", false, threads), &partial, &dest);
        assert_eq!(a.counters.failed, 2);
        // Run B continues A; k/025 and k/031 fail.
        let cp: Checkpoint =
            serde_json::from_slice(&dest.get(&checkpoint_key("a")).unwrap()).unwrap();
        fail_blob(&dest, b"file 25\n", 4);
        fail_blob(&dest, b"file 31\n", 4);
        let mut b = job("b", false, threads);
        b.resume = Some(Resume {
            run: "a".into(),
            checkpoint: cp,
        });
        go(&b, &source, &dest);
        let failed = failed_of(&dest, &["a", "b"]);
        assert_eq!(
            failed.keys().cloned().collect::<Vec<_>>(),
            vec!["k/003", "k/007", "k/025", "k/031"]
        );
        assert_eq!(failed["k/003"], 7, "with its listed size");

        // Pick-up C retries those four; k/007 fails again.
        fail_blob(&dest, b"file 7\n", 4);
        let (keys, bytes) = pigeon_ingest::pickup::chosen(&failed);
        assert_eq!(bytes, 7 + 7 + 8 + 8);
        let mut c = job("c", false, threads);
        c.only_keys = Some(keys.clone());
        c.resume = Some(fenced("b"));
        let picked = go(&c, &source, &dest);
        assert_eq!(picked.counters.listed, 4);
        assert_eq!(picked.counters.uploaded, 3);
        assert_eq!(picked.counters.failed, 1);
        let got: Vec<String> = dest.lines("c").into_iter().map(|l| l.origin.key).collect();
        assert_eq!(got, keys, "exactly the failed keys, in order");
        // Across the chain only k/007 is still failed.
        let left = failed_of(&dest, &["a", "b", "c"]);
        assert_eq!(left.keys().cloned().collect::<Vec<_>>(), vec!["k/007"]);
        // An older runner reads the job without only_keys: its fenced resume lists nothing.
        let mut old = c.clone();
        old.run = "c-old".into();
        old.only_keys = None;
        assert_eq!(go(&old, &source, &MemDest::default()).counters.listed, 0);
    }
}

/// The pick-up of a sharded run takes the union of its shards' failures in one unsharded run.
#[test]
fn ingest_failed_pickup_unites_a_sharded_runs_shards() {
    use pigeon_ingest::manifest::fenced;
    use pigeon_ingest::shard::jobs;
    let source = numbered(60, 7);
    let dest = MemDest::default();
    for i in [2u32, 11, 23, 37, 41, 58] {
        fail_blob(&dest, format!("file {i}\n").as_bytes(), 4);
    }
    let shards = jobs(&job("sh", false, 8), 3);
    for j in &shards {
        go(j, &source, &dest);
    }
    let runs: Vec<&str> = shards.iter().map(|j| j.run.as_str()).collect();
    let failed = failed_of(&dest, &runs);
    assert_eq!(
        failed.keys().cloned().collect::<Vec<_>>(),
        vec!["k/002", "k/011", "k/023", "k/037", "k/041", "k/058"]
    );
    let mut pick = job("sh-retry", false, 8);
    pick.only_keys = Some(failed.keys().cloned().collect());
    pick.resume = Some(fenced("sh"));
    let report = go(&pick, &source, &dest);
    assert_eq!(report.counters.listed, 6);
    assert_eq!(report.counters.uploaded, 6);
    let mut all = runs.clone();
    all.push("sh-retry");
    assert!(failed_of(&dest, &all).is_empty());
}

/// The `only` argument: "failed", "too_large", both in a list; nothing else.
#[test]
fn ingest_only_argument_names_failed_and_too_large() {
    use pigeon_capabilities::ingest::throughput::only_arg;
    use serde_json::json;
    let only = |v| only_arg(&json!({ "only": v }));
    assert!(!only_arg(&json!({})).unwrap().any());
    let f = only(json!("failed")).unwrap();
    assert!(f.failed && !f.too_large);
    let t = only(json!("too_large")).unwrap();
    assert!(!t.failed && t.too_large);
    let both = only(json!(["failed", "too_large"])).unwrap();
    assert!(both.failed && both.too_large && both.any());
    assert!(only(json!("everything")).is_err());
    assert!(only(json!([])).is_err());
    assert!(only(json!(["failed", 3])).is_err());
    assert!(only(json!(true)).is_err());
}

/// A source whose listing carries an ETag per key, counting the objects opened.
struct Tagged<'a> {
    inner: &'a MemSource,
    etags: HashMap<String, String>,
    opened: Mutex<Vec<String>>,
}

impl Source for Tagged<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let mut page = self.inner.list(after, token)?;
        for o in &mut page.objects {
            o.etag = self.etags.get(&o.key).cloned();
        }
        Ok(page)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        self.opened.lock().unwrap().push(key.to_string());
        self.inner.open(key)
    }
}

/// R2 in memory with the D1 index beside it, answering `sightings-many` as the Data Worker does.
struct Indexed {
    dest: MemDest,
    db: Mutex<rusqlite::Connection>,
    /// Answer every index lookup with an error (an older Data Worker).
    broken: bool,
    asked: AtomicU64,
}

impl Dest for Indexed {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.dest.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        self.dest.put_blob(key, body, size, m)
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.dest.head_many(keys)
    }
    fn known_sources(
        &self,
        account: &str,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<Option<pigeon_ingest::unchanged::Known>>, Error> {
        use pigeon_ingest::unchanged::{SightingsMany, reply, statements, valid_request};
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.broken {
            return Err(Error::Dest("managed destination refused HTTP 403".into()));
        }
        assert!(valid_request(&SightingsMany {
            account: account.into(),
            bucket: bucket.into(),
            keys: keys.to_vec(),
        }));
        let db = self.db.lock().unwrap();
        let mut rows = Vec::new();
        for s in statements(account, bucket, keys) {
            assert!(s.params.len() <= pigeon_ingest::index::MAX_PARAMS);
            rows.extend(sql_rows(&db, &s));
        }
        Ok(reply(keys, &rows).known)
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        self.dest.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.dest.get_object(key)
    }
}

fn go_indexed(job: &JobSpec, source: &dyn Source, dest: &Indexed) -> Report {
    let mut report = run(&Run {
        job,
        source,
        dest,
        spool: &MemSpool,
        clock: &Fixed,
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    report.timings = None;
    report
}

/// A first live run over 1,200 tagged objects (k/003 failing), indexed; then the source changes:
/// k/001 gets new bytes of the same size (a new ETag), k/002's listing a new size under its old
/// ETag, k/004 becomes a copy of k/000's bytes (a new ETag), and k/1200 is new.
fn unchanged_setup() -> (MemSource, HashMap<String, String>, Indexed) {
    let first = numbered(1_200, 97);
    let etags: HashMap<String, String> = first
        .objs
        .keys()
        .map(|k| (k.clone(), format!("\"{k}-v1\"")))
        .collect();
    let dest = Indexed {
        dest: MemDest::default(),
        db: Mutex::new(index_db()),
        broken: false,
        asked: AtomicU64::new(0),
    };
    fail_blob(&dest.dest, b"file 3\n", 4);
    let source = Tagged {
        inner: &first,
        etags: etags.clone(),
        opened: Mutex::new(Vec::new()),
    };
    let report = go_indexed(&job("first", false, 8), &source, &dest);
    assert_eq!(report.counters.unchanged, 0, "nothing is indexed yet");
    assert_eq!(report.counters.failed, 1);
    index_run(&dest.db.lock().unwrap(), &dest.dest, "first", false, false);

    let mut objs = first.objs.clone();
    objs.insert("k/001".into(), b"FILE 1\n".to_vec());
    objs.insert("k/002".into(), b"file 2 grew\n".to_vec());
    objs.insert("k/004".into(), b"file 0\n".to_vec());
    objs.insert("k/1200".into(), b"file 1200\n".to_vec());
    let mut etags = etags;
    etags.insert("k/001".into(), "\"k/001-v2\"".into());
    etags.insert("k/004".into(), "\"k/004-v2\"".into());
    etags.insert("k/1200".into(), "\"k/1200-v1\"".into());
    (
        MemSource {
            objs,
            page: 97,
            jitter_us: 50,
        },
        etags,
        dest,
    )
}

/// An object is recorded `unchanged`, unread, only for the exact key, ETag and size of a live
/// sighting of a stored blob; a new ETag or size, a sighting of a failed write, or revalidate
/// reads it again. Serial and parallel engines decide the same, the counters and report say so,
/// and an unchanged line makes no sighting.
#[test]
fn ingest_skips_unchanged_objects_by_key_etag_and_size() {
    let mut runs = Vec::new();
    for threads in [1, 64] {
        let (objs, etags, dest) = unchanged_setup();
        let source = Tagged {
            inner: &objs,
            etags,
            opened: Mutex::new(Vec::new()),
        };
        let sightings_before = sql_count(
            &dest.db.lock().unwrap(),
            "SELECT COUNT(*) FROM index_sightings",
        );
        let report = go_indexed(&job("second", false, threads), &source, &dest);
        let c = &report.counters;
        assert_eq!(c.listed, 1_201);
        // Every first-run object but k/001, k/002 (changed), k/003 (failed) and k/004 (new
        // ETag): 1,196 unchanged, none of them read.
        assert_eq!(c.unchanged, 1_196);
        assert_eq!(
            c.unchanged_bytes,
            report.counters.listed_bytes - (7 + 12 + 7 + 7 + 10)
        );
        let mut opened = source.opened.lock().unwrap().clone();
        opened.sort();
        assert_eq!(opened, vec!["k/001", "k/002", "k/003", "k/004", "k/1200"]);
        assert_eq!(c.bytes_read, 7 + 12 + 7 + 7 + 10);
        // One lookup a listing page, in each run.
        assert_eq!(dest.asked.load(Ordering::SeqCst), 13 + 13);
        let lines = dest.dest.lines("second");
        let of = |k: &str| lines.iter().find(|l| l.origin.key == k).unwrap().clone();
        let same = of("k/000");
        assert_eq!(
            (same.verdict, same.reason),
            (Verdict::Unchanged, Reason::SameSource)
        );
        assert_eq!(same.sha256, metrics(b"file 0\n").sha256);
        assert_eq!(same.r2_key, Some(blob_key(&same.sha256)));
        assert_eq!(same.origin.etag.as_deref(), Some("\"k/000-v1\""));
        assert_eq!(of("k/001").verdict, Verdict::Upload);
        assert_eq!(of("k/002").verdict, Verdict::Upload);
        assert_eq!(
            of("k/003").verdict,
            Verdict::Upload,
            "a failed write is read again"
        );
        // A copy of an unchanged object's bytes is a duplicate seen in this run.
        assert_eq!(
            (of("k/004").verdict, of("k/004").reason),
            (Verdict::Duplicate, Reason::SeenInRun)
        );
        // Unchanged lines add no sightings; only the new object does.
        index_run(&dest.db.lock().unwrap(), &dest.dest, "second", false, false);
        let db = dest.db.lock().unwrap();
        assert_eq!(
            sql_count(&db, "SELECT COUNT(*) FROM index_sightings"),
            sightings_before + 1
        );
        assert_eq!(
            sql_count(
                &db,
                "SELECT COUNT(*) FROM index_sightings WHERE decision = 'unchanged'"
            ),
            0
        );
        drop(db);
        runs.push((report, lines));
    }
    assert_eq!(runs[0], runs[1], "serial and parallel decide the same");

    // revalidate reads every object; a dry run uses the index but indexes nothing.
    for threads in [1, 64] {
        let (objs, etags, dest) = unchanged_setup();
        let source = Tagged {
            inner: &objs,
            etags: etags.clone(),
            opened: Mutex::new(Vec::new()),
        };
        let mut again = job("again", false, threads);
        again.revalidate = true;
        let report = go_indexed(&again, &source, &dest);
        assert_eq!(report.counters.unchanged, 0);
        assert_eq!(source.opened.lock().unwrap().len(), 1_201);
        assert_eq!(
            dest.asked.load(Ordering::SeqCst),
            13,
            "only the first run asked"
        );

        let (objs, etags, dest) = unchanged_setup();
        let source = Tagged {
            inner: &objs,
            etags,
            opened: Mutex::new(Vec::new()),
        };
        let dry = go_indexed(&job("dry", true, threads), &source, &dest);
        assert_eq!(dry.counters.unchanged, 1_196);
        let before = sql_count(
            &dest.db.lock().unwrap(),
            "SELECT COUNT(*) FROM index_sightings",
        );
        index_run(&dest.db.lock().unwrap(), &dest.dest, "dry", true, false);
        assert_eq!(
            sql_count(
                &dest.db.lock().unwrap(),
                "SELECT COUNT(*) FROM index_sightings"
            ),
            before
        );
    }

    // An older Data Worker refuses the lookup: after three refusals the run stops asking and
    // reads everything, as before.
    let (objs, etags, mut dest) = unchanged_setup();
    dest.broken = true;
    dest.asked.store(0, Ordering::SeqCst);
    let source = Tagged {
        inner: &objs,
        etags,
        opened: Mutex::new(Vec::new()),
    };
    let report = go_indexed(&job("old", false, 64), &source, &dest);
    assert_eq!(report.counters.unchanged, 0);
    assert_eq!(report.counters.listed, 1_201);
    assert_eq!(dest.asked.load(Ordering::SeqCst), 3);
}

/// The rule itself: a non-empty, equal ETag and an equal size, with a real SHA-256.
#[test]
fn ingest_unchanged_rule_needs_etag_and_size() {
    use pigeon_ingest::metrics::Kind;
    use pigeon_ingest::unchanged::{Known, same};
    let k = Known {
        etag: Some("\"abc\"".into()),
        size: 10,
        sha256: "a".repeat(64),
        blake3: "b".repeat(64),
        mime: "text/plain".into(),
        kind: Kind::Text,
        flags: Vec::new(),
    };
    assert!(same(&k, Some("\"abc\""), 10));
    assert!(!same(&k, Some("\"abd\""), 10));
    assert!(!same(&k, Some("\"abc\""), 11));
    assert!(!same(&k, None, 10));
    let no_etag = Known {
        etag: None,
        ..k.clone()
    };
    assert!(!same(&no_etag, None, 10));
    let empty = Known {
        etag: Some(String::new()),
        ..k.clone()
    };
    assert!(!same(&empty, Some(""), 10));
    let not_a_hash = Known {
        sha256: "x".into(),
        ..k.clone()
    };
    assert!(!same(&not_a_hash, Some("\"abc\""), 10));
}

// ---- head-of-line blocking (docs/plans/ingest-head-of-line.md) ----

/// R2 in memory whose upload of one slow blob waits until the objects listed after it have
/// made progress (or a timeout), with an index that knows the `u/` objects unchanged. It checks
/// every checkpoint written while the slow upload is unfinished.
struct Gated {
    dest: MemDest,
    slow: String,
    /// Uploads of other blobs the slow one waits for; 0 does not wait.
    wait_for: u64,
    others: AtomicU64,
    slow_done: AtomicBool,
    /// Whether the slow upload was let go by progress behind it, not by the timeout.
    released: AtomicBool,
    /// Checkpoints written while the slow upload was unfinished that passed its key.
    passed: Mutex<Vec<String>>,
    known: HashMap<String, pigeon_ingest::unchanged::Known>,
}

impl Dest for Gated {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.dest.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        if key == self.slow {
            if self.wait_for > 0 {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while std::time::Instant::now() < until {
                    if self.others.load(Ordering::SeqCst) >= self.wait_for {
                        self.released.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            let out = self.dest.put_blob(key, body, size, m);
            self.slow_done.store(true, Ordering::SeqCst);
            return out;
        }
        let out = self.dest.put_blob(key, body, size, m);
        self.others.fetch_add(1, Ordering::SeqCst);
        out
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.dest.head_many(keys)
    }
    fn known_sources(
        &self,
        _: &str,
        _: &str,
        keys: &[String],
    ) -> Result<Vec<Option<pigeon_ingest::unchanged::Known>>, Error> {
        Ok(keys.iter().map(|k| self.known.get(k).cloned()).collect())
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        if key == checkpoint_key("hol") && !self.slow_done.load(Ordering::SeqCst) {
            let cp: Checkpoint = serde_json::from_slice(body).unwrap();
            if let Some(after) = cp.after_key {
                self.passed.lock().unwrap().push(after);
            }
        }
        self.dest.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.dest.get_object(key)
    }
}

/// A source with an ETag per key that raises `stop` when `stop_at` is opened.
struct TaggedStop<'a> {
    inner: &'a MemSource,
    stop_at: Option<(String, Arc<AtomicBool>)>,
    opened: Mutex<Vec<String>>,
}

impl Source for TaggedStop<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let mut page = self.inner.list(after, token)?;
        for o in &mut page.objects {
            o.etag = Some(format!("\"{}\"", o.key));
        }
        Ok(page)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if let Some((at, flag)) = &self.stop_at
            && at == key
        {
            flag.store(true, Ordering::SeqCst);
        }
        self.opened.lock().unwrap().push(key.to_string());
        self.inner.open(key)
    }
}

/// A large slow object first in listing order, then 3,000 objects the index knows unchanged,
/// then 120 small new ones and a second large object.
fn head_of_line(wait_for: u64) -> (MemSource, Gated) {
    let big = |seed: u8| {
        let mut b = vec![seed; pigeon_ingest::engine::LARGE_BYTES as usize + 1];
        b[0] = b'!';
        b
    };
    let mut objs = BTreeMap::new();
    objs.insert("a/big-1".to_string(), big(1));
    for i in 0..3_000 {
        objs.insert(format!("u/{i:04}"), format!("unchanged {i}\n").into_bytes());
    }
    for i in 0..120 {
        objs.insert(format!("w/{i:03}"), format!("new {i}\n").into_bytes());
    }
    objs.insert("z/big-2".to_string(), big(2));
    let known = objs
        .iter()
        .filter(|(k, _)| k.starts_with("u/"))
        .map(|(k, v)| {
            let m = metrics(v);
            (
                k.clone(),
                pigeon_ingest::unchanged::Known {
                    etag: Some(format!("\"{k}\"")),
                    size: v.len() as u64,
                    sha256: m.sha256,
                    blake3: m.blake3,
                    mime: m.mime,
                    kind: m.kind,
                    flags: Vec::new(),
                },
            )
        })
        .collect();
    let slow = blob_key(&metrics(&objs["a/big-1"]).sha256);
    (
        MemSource {
            objs,
            page: 500,
            jitter_us: 0,
        },
        Gated {
            dest: MemDest::default(),
            slow,
            wait_for,
            others: AtomicU64::new(0),
            slow_done: AtomicBool::new(false),
            released: AtomicBool::new(false),
            passed: Mutex::new(Vec::new()),
            known,
        },
    )
}

fn go_gated(job: &JobSpec, source: &dyn Source, dest: &Gated, stop: &AtomicBool) -> Report {
    run(&Run {
        job,
        source,
        dest,
        spool: &MemSpool,
        clock: &Fixed,
        stop,
        watch: None,
    })
    .unwrap()
}

/// A slow large upload at the head of the listing no longer stalls the run: thousands of
/// unchanged objects and every new one behind it are decided (and the new ones uploaded) while
/// it uploads, far past the in-flight window; the checkpoint never passes the unfinished
/// object; large objects in flight stay bounded; and the decisions, lines, parts and report are
/// the serial engine's.
#[test]
fn ingest_slow_head_does_not_stall_the_objects_behind_it() {
    let threads = 16;
    let (inner, serial_dest) = head_of_line(0);
    let source = TaggedStop {
        inner: &inner,
        stop_at: None,
        opened: Mutex::new(Vec::new()),
    };
    let mut serial = go_gated(
        &job("hol", false, 1),
        &source,
        &serial_dest,
        &AtomicBool::new(false),
    );
    assert_eq!(serial.counters.unchanged, 3_000);
    serial.timings = None;

    // The head's upload waits for every other upload behind it (120 small ones and the second
    // large one), which the old window (64 objects in flight or waiting in order) never let
    // through.
    let (inner, gated) = head_of_line(121);
    let source = TaggedStop {
        inner: &inner,
        stop_at: None,
        opened: Mutex::new(Vec::new()),
    };
    let mut parallel = go_gated(
        &job("hol", false, threads),
        &source,
        &gated,
        &AtomicBool::new(false),
    );
    assert!(
        gated.released.load(Ordering::SeqCst),
        "the objects behind the slow head made progress while it uploaded"
    );
    assert!(
        gated.passed.lock().unwrap().is_empty(),
        "no checkpoint passed the unfinished head"
    );
    let t = parallel.timings.take().unwrap();
    assert!(t.backlog_max > 3_000, "backlog {}", t.backlog_max);
    assert!(
        (1..=u64::from(threads / 4)).contains(&t.large_in_flight_max),
        "large in flight {}",
        t.large_in_flight_max
    );
    assert_eq!(serial, parallel);
    assert_eq!(serial_dest.dest.lines("hol"), gated.dest.lines("hol"));
    assert_eq!(
        serial_dest.dest.get(&checkpoint_key("hol")),
        gated.dest.get(&checkpoint_key("hol"))
    );
    assert_eq!(
        stored(&serial_dest.dest, "blobs/"),
        stored(&gated.dest, "blobs/")
    );
    let lines = gated.dest.lines("hol");
    assert_eq!(lines[0].origin.key, "a/big-1");
    assert_eq!(lines[0].verdict, Verdict::Upload);
    assert_eq!(lines.last().unwrap().origin.key, "z/big-2");
    assert!(
        source
            .opened
            .lock()
            .unwrap()
            .iter()
            .all(|k| !k.starts_with("u/")),
        "unchanged objects are never read"
    );
}

/// A stop while a slow head uploads: the checkpoint written at once does not pass the head, and
/// a continuation of the same run finishes the rest with every object recorded exactly once, in
/// listing order.
#[test]
fn ingest_stop_behind_a_slow_head_loses_and_repeats_nothing() {
    let (inner, gated) = head_of_line(40);
    let flag = Arc::new(AtomicBool::new(false));
    let source = TaggedStop {
        inner: &inner,
        stop_at: Some(("w/010".into(), Arc::clone(&flag))),
        opened: Mutex::new(Vec::new()),
    };
    let first = go_gated(&job("hol", false, 16), &source, &gated, &flag);
    assert_eq!(first.state, pigeon_ingest::manifest::RunState::Stopped);
    assert!(
        gated.passed.lock().unwrap().is_empty(),
        "no checkpoint passed the unfinished head"
    );
    let source = TaggedStop {
        inner: &inner,
        stop_at: None,
        opened: Mutex::new(Vec::new()),
    };
    let again = go_gated(
        &job("hol", false, 16),
        &source,
        &gated,
        &AtomicBool::new(false),
    );
    assert_eq!(again.state, pigeon_ingest::manifest::RunState::Done);
    let keys: Vec<String> = gated
        .dest
        .lines("hol")
        .into_iter()
        .map(|l| l.origin.key)
        .collect();
    let want: Vec<String> = inner.objs.keys().cloned().collect();
    assert_eq!(keys, want, "every object once, in listing order");
    assert_eq!(again.counters.listed, want.len() as u64);
    assert_eq!(again.counters.failed, 0);
}

/// An object of `parts` full multipart parts and a short tail, different in every part.
fn multipart_object(parts: usize, tail: usize) -> Vec<u8> {
    use pigeon_ingest::immutable_multipart::PART_BYTES;
    let mut bytes = vec![0u8; parts * PART_BYTES as usize + tail];
    for (i, chunk) in bytes.chunks_mut(4096).enumerate() {
        chunk.fill((i % 251) as u8);
    }
    bytes
}

/// The Data Worker's part checkpoint, in memory: each part proves its bytes once, then pins,
/// "uploads" (records its bytes) and confirms under a lock, as the Worker's compare-and-swap
/// loop does, after a delay that makes parts finish out of order.
struct FakeUpload {
    checkpoint: Mutex<pigeon_ingest::immutable_multipart::Checkpoint>,
    stored: Mutex<BTreeMap<u32, Vec<u8>>>,
}

impl FakeUpload {
    /// An open upload of `size` bytes whose SHA-256 is `sha`.
    fn new(sha: &str, size: u64) -> Self {
        use pigeon_ingest::immutable_multipart::{Checkpoint, Write};
        let write = Write::new(&blob_key(sha), size, "c".repeat(64)).unwrap();
        Self {
            checkpoint: Mutex::new(Checkpoint::new(write)),
            stored: Mutex::new(BTreeMap::new()),
        }
    }

    fn part(&self, number: u32, prefix: Option<&str>, bytes: &[u8]) -> Result<(), Error> {
        use pigeon_ingest::backup_digest::BackupDigest;
        use pigeon_ingest::immutable_multipart::{PART_BYTES, PartAction};
        let prefix = prefix.map(|hex| {
            BackupDigest::from_state_hex(hex, u64::from(number - 1) * PART_BYTES).unwrap()
        });
        let proof = self
            .checkpoint
            .lock()
            .unwrap()
            .prove(number, bytes, prefix)
            .ok_or_else(|| Error::Dest("part does not match".into()))?;
        match self.checkpoint.lock().unwrap().pin_proof(&proof) {
            Some(PartAction::Upload) => {}
            Some(PartAction::Replay) => return Ok(()),
            None => return Err(Error::Dest("pin refused".into())),
        }
        // Earlier parts take longer, so later ones confirm first.
        std::thread::sleep(std::time::Duration::from_millis(u64::from(40 / number)));
        self.stored.lock().unwrap().insert(number, bytes.to_vec());
        let etag = format!("{number:032x}");
        self.checkpoint
            .lock()
            .unwrap()
            .confirm_proof(&proof, &etag)
            .ok_or_else(|| Error::Dest("confirm refused".into()))
    }

    fn published(&self) -> Option<Vec<u8>> {
        self.checkpoint.lock().unwrap().completion_xml()?;
        Some(
            self.stored
                .lock()
                .unwrap()
                .values()
                .flatten()
                .copied()
                .collect(),
        )
    }
}

/// docs/plans/ingest-head-of-line.md, slice b: a large file's parts go up concurrently, each
/// with the SHA-256 state before it; the checkpoint advances only over a verified chain and
/// publishes exactly the object's bytes. Serial sending (an older Worker) still works, and the
/// parts in flight stay within the per-file and per-runner bounds.
#[test]
fn ingest_multipart_parts_upload_concurrently_and_publish_the_exact_bytes() {
    use pigeon_ingest::immutable_multipart::{PARALLEL, PartGauge, send_parts};

    let bytes = multipart_object(2, 1000);
    let (sha, size) = (
        pigeon_ingest::datastore::sha256_hex(&bytes),
        bytes.len() as u64,
    );
    for parallel in [1, PARALLEL as usize] {
        let upload = FakeUpload::new(&sha, size);
        let gauge = PartGauge::default();
        let mut body = Cursor::new(bytes.clone());
        send_parts(
            &mut body,
            bytes.len() as u64,
            parallel,
            &gauge,
            &|n, prefix, part| {
                assert_eq!(prefix.is_some(), parallel > 1);
                upload.part(n, prefix, part)
            },
        )
        .unwrap();
        assert_eq!(upload.published().as_deref(), Some(bytes.as_slice()));
        if parallel == 1 {
            assert_eq!(gauge.max(), 1);
        } else {
            // Three parts: all of them at once at most.
            assert!((2..=3).contains(&gauge.max()), "{}", gauge.max());
        }
    }

    // A runner-wide bound holds across files sent at once.
    let gauge = PartGauge::new(2);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                let upload = FakeUpload::new(&sha, size);
                let mut body = Cursor::new(bytes.clone());
                send_parts(&mut body, bytes.len() as u64, 4, &gauge, &|n, p, b| {
                    upload.part(n, p, b)
                })
                .unwrap();
                assert!(upload.published().is_some());
            });
        }
    });
    assert!(gauge.max() <= 2);

    // A body that fails part way fails the send, and nothing can be published.
    let upload = FakeUpload::new(&sha, size);
    let mut short = Cursor::new(bytes[..bytes.len() - 10].to_vec());
    assert!(
        send_parts(
            &mut short,
            bytes.len() as u64,
            4,
            &PartGauge::default(),
            &|n, p, b| upload.part(n, p, b)
        )
        .is_err()
    );
    assert!(upload.published().is_none());
}

/// The chain is checked: a part whose stated prefix is not the verified state before it never
/// advances (so the upload cannot complete), other bytes for a pinned part are refused, a last
/// part must finish the object's SHA-256, parts too far ahead are refused, a replay is a
/// replay, and a checkpoint saved by the older Worker (no `ahead`) still reads and completes.
#[test]
fn ingest_multipart_chain_refuses_parts_that_do_not_follow() {
    use pigeon_ingest::backup_digest::BackupDigest;
    use pigeon_ingest::immutable_multipart::{AHEAD, Checkpoint, PART_BYTES, PartAction};

    let bytes = multipart_object(3, 77);
    let part = |n: u32| {
        let start = (n as usize - 1) * PART_BYTES as usize;
        &bytes[start..(start + PART_BYTES as usize).min(bytes.len())]
    };
    let prefixes: Vec<BackupDigest> = (1..=4u32)
        .scan(BackupDigest::default(), |d, n| {
            let before = d.clone();
            if n < 4 {
                d.update(part(n)).unwrap();
            }
            Some(before)
        })
        .collect();
    let prefix_of = |n: u32| prefixes[n as usize - 1].clone();
    let etag = |n: u32| format!("{n:032x}");
    let sha = pigeon_ingest::datastore::sha256_hex(&bytes);
    let fresh = || {
        Checkpoint::new(
            pigeon_ingest::immutable_multipart::Write::new(
                &blob_key(&sha),
                bytes.len() as u64,
                "c".repeat(64),
            )
            .unwrap(),
        )
    };

    // Out of order with true prefixes: completes only once every part is in.
    let mut cp = fresh();
    for n in [4, 2, 3] {
        let proof = cp.prove(n, part(n), Some(prefix_of(n))).unwrap();
        assert_eq!(cp.pin_proof(&proof), Some(PartAction::Upload));
        cp.confirm_proof(&proof, &etag(n)).unwrap();
        assert!(cp.completion_xml().is_none());
    }
    // It survives a save and load mid-way.
    let mut cp: Checkpoint = serde_json::from_str(&serde_json::to_string(&cp).unwrap()).unwrap();
    let proof = cp.prove(1, part(1), None).unwrap();
    assert_eq!(cp.pin_proof(&proof), Some(PartAction::Upload));
    cp.confirm_proof(&proof, &etag(1)).unwrap();
    let xml = cp.completion_xml().unwrap();
    assert!(xml.contains("<PartNumber>4</PartNumber>"));
    assert_eq!(cp.pin(2, part(2)), Some(PartAction::Replay));

    // A false prefix for part 3 (the state of other bytes) pins, uploads, and never advances.
    let mut cp = fresh();
    let mut other = BackupDigest::default();
    other.update(&vec![9u8; 2 * PART_BYTES as usize]).unwrap();
    let liar = cp.prove(3, part(3), Some(other)).unwrap();
    assert_eq!(cp.pin_proof(&liar), Some(PartAction::Upload));
    cp.confirm_proof(&liar, &etag(3)).unwrap();
    for n in [1, 2, 4] {
        let proof = cp.prove(n, part(n), Some(prefix_of(n))).unwrap();
        cp.pin_proof(&proof).unwrap();
        cp.confirm_proof(&proof, &etag(n)).unwrap();
    }
    assert!(
        cp.completion_xml().is_none(),
        "a broken chain never completes"
    );
    // The true prefix for the same bytes is refused: the pin holds its stated prefix.
    let honest = cp.prove(3, part(3), Some(prefix_of(3))).unwrap();
    assert_eq!(cp.pin_proof(&honest), None);

    // Other bytes for a pinned part, a wrong last part, a prefix of the wrong length, and a
    // part too far ahead are refused.
    let mut cp = fresh();
    let p2 = cp.prove(2, part(2), Some(prefix_of(2))).unwrap();
    cp.pin_proof(&p2).unwrap();
    let mut changed = part(2).to_vec();
    changed[5] ^= 1;
    let p2x = cp.prove(2, &changed, Some(prefix_of(2))).unwrap();
    assert_eq!(cp.pin_proof(&p2x), None);
    let mut last = part(4).to_vec();
    last[0] ^= 1;
    assert!(cp.prove(4, &last, Some(prefix_of(4))).is_none());
    assert!(cp.prove(3, part(3), Some(prefix_of(2))).is_none());
    let unchained = cp.prove(3, part(3), None).unwrap();
    assert_eq!(
        cp.pin_proof(&unchained),
        None,
        "only the next part may come without a prefix"
    );
    let far = AHEAD + 2;
    let size = u64::from(far) * PART_BYTES + 1;
    let mut big = Checkpoint::new(
        pigeon_ingest::immutable_multipart::Write::new(
            &blob_key(&"d".repeat(64)),
            size,
            "c".repeat(64),
        )
        .unwrap(),
    );
    let zeros = BackupDigest::from_state_hex(
        &BackupDigest::default().state_hex(),
        u64::from(far - 1) * PART_BYTES,
    )
    .unwrap();
    let proof = big.prove(far, part(1), Some(zeros)).unwrap();
    assert_eq!(big.pin_proof(&proof), None, "too far ahead");

    // A checkpoint the older Worker saved, with a pin of its next part, reads and completes.
    let mut cp = fresh();
    cp.pin(1, part(1)).unwrap();
    let mut saved: serde_json::Value = serde_json::to_value(&cp).unwrap();
    let ahead = saved.as_object_mut().unwrap().remove("ahead");
    assert!(ahead.is_some());
    saved["pending"] = serde_json::json!(pigeon_ingest::datastore::sha256_hex(part(1)));
    let mut old: Checkpoint = serde_json::from_value(saved).unwrap();
    assert_eq!(old.pin(1, part(1)), Some(PartAction::Upload));
    for n in 1..=4 {
        old.confirm(n, part(n), &etag(n)).unwrap();
    }
    assert!(old.completion_xml().is_some());
}

/// [`MemDest`] with its small blob writes sent through a [`Batcher`], as the runner sends them
/// by `put-many`: each batch's writes are made one by one, each with its own result.
struct BatchedMem<'a> {
    inner: &'a MemDest,
    batcher: pigeon_ingest::batch::Batcher,
    /// Every write sent in a batch, by key.
    sent: Mutex<HashMap<String, u32>>,
}

impl Dest for BatchedMem<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.inner.head(key)
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.inner.head_many(keys)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .map_err(|e| Error::Dest(e.to_string()))?;
        let small = pigeon_ingest::batch::Small {
            key: key.into(),
            sha256: m.sha256.clone(),
            blake3: m.blake3.clone(),
            bytes,
        };
        assert_eq!(small.bytes.len() as u64, size);
        self.batcher.put(small, &|items| {
            items
                .iter()
                .map(|s| {
                    *self.sent.lock().unwrap().entry(s.key.clone()).or_default() += 1;
                    self.inner.put_blob(
                        &s.key,
                        &mut Cursor::new(s.bytes.clone()),
                        s.bytes.len() as u64,
                        &metrics(&s.bytes),
                    )
                })
                .collect()
        })
    }
    fn put_object(&self, key: &str, body: &[u8], content_type: &str) -> Result<(), Error> {
        self.inner.put_object(key, body, content_type)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_object(key)
    }
}

/// docs/plans/ingest-fast-small.md, slice 2c: small payloads written together. The `put-many`
/// body carries exactly its items within the limits; a batch's results map to what `put-blob`
/// answers; queued writes go together while a request is in flight, a lone one at once; and a
/// run through the batcher makes the serial engine's decisions, a failed write tried again
/// alone, never the writes that succeeded with it.
#[test]
fn ingest_small_payloads_are_written_in_batches() {
    use pigeon_ingest::batch::{Batcher, Small};
    use pigeon_ingest::managed_destination::{
        PUT_MANY, PUT_MANY_BYTES, PUT_MANY_ITEM, PutItem, PutResult, decode_put_many,
        encode_put_many,
    };
    let item = |n: usize, size: usize| {
        let bytes = vec![n as u8; size];
        let m = metrics(&bytes);
        (
            PutItem {
                key: blob_key(&m.sha256),
                sha256: m.sha256,
                blake3: m.blake3,
                size: size as u64,
            },
            bytes,
        )
    };
    let framed = |items: &[(PutItem, Vec<u8>)]| {
        encode_put_many(
            &items
                .iter()
                .map(|(i, b)| (i.clone(), b.as_slice()))
                .collect::<Vec<_>>(),
        )
    };
    let three: Vec<_> = (0..3).map(|n| item(n, 10 + n)).collect();
    let body = framed(&three);
    let decoded = decode_put_many(&body).unwrap();
    assert_eq!(decoded.len(), 3);
    for ((a, b), (c, d)) in decoded.iter().zip(&three) {
        assert_eq!((a, *b), (c, d.as_slice()));
    }
    // Malformed or over the limits: refused whole.
    assert!(decode_put_many(&body[..body.len() - 1]).is_none());
    assert!(decode_put_many(&[body.as_slice(), b"x"].concat()).is_none());
    assert!(decode_put_many(&framed(&[])).is_none());
    assert!(decode_put_many(&framed(&[item(1, PUT_MANY_ITEM as usize + 1)])).is_none());
    let many: Vec<_> = (0..=PUT_MANY).map(|n| item(n, 1)).collect();
    assert!(decode_put_many(&framed(&many)).is_none());
    let heavy: Vec<_> = (0..=(PUT_MANY_BYTES / PUT_MANY_ITEM) as usize)
        .map(|n| item(n, PUT_MANY_ITEM as usize))
        .collect();
    assert!(decode_put_many(&framed(&heavy)).is_none());
    let mut lying = three.clone();
    lying[1].0.size += 1;
    assert!(decode_put_many(&framed(&lying)).is_none());
    // Each item's answer is what `put-blob` alone answers.
    let ok = PutResult {
        status: 201,
        created: true,
        error: None,
    };
    assert_eq!(ok.outcome(), Ok(()));
    let same = PutResult {
        status: 200,
        created: false,
        error: None,
    };
    assert_eq!(same.outcome(), Err(Error::Exists));
    assert_eq!(
        PutResult::refused(429, "run write budget exhausted").outcome(),
        Err(Error::Exhausted)
    );
    assert!(matches!(
        PutResult::refused(422, "payload length or digest mismatch").outcome(),
        Err(Error::Dest(e)) if e.contains("422")
    ));

    // One request in flight at a time: a lone write goes at once; the seven queued behind it
    // go together in the next, each with its own result.
    let batcher = Batcher::new(1, PUT_MANY, PUT_MANY_BYTES);
    let sizes = Mutex::new(Vec::new());
    let started = AtomicBool::new(false);
    let send = |items: &[Small]| {
        if !started.swap(true, Ordering::SeqCst) {
            // Hold the first request until the rest are queued behind it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while batcher.queued() < 7 && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
        sizes.lock().unwrap().push(items.len());
        items
            .iter()
            .map(|s| {
                if s.key == "k3" {
                    Err(Error::Dest("HTTP 500".into()))
                } else {
                    Ok(())
                }
            })
            .collect()
    };
    let small = |key: &str| Small {
        key: key.into(),
        sha256: String::new(),
        blake3: String::new(),
        bytes: vec![0; 3],
    };
    let results: Vec<(String, Result<(), Error>)> = std::thread::scope(|scope| {
        let first = scope.spawn(|| ("k0".to_string(), batcher.put(small("k0"), &send)));
        while !started.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let rest: Vec<_> = (1..8)
            .map(|n| {
                let key = format!("k{n}");
                let (batcher, send) = (&batcher, &send);
                scope.spawn(move || {
                    let result = batcher.put(small(&key), send);
                    (key, result)
                })
            })
            .collect();
        std::iter::once(first)
            .chain(rest)
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert_eq!(*sizes.lock().unwrap(), [1, 7]);
    for (key, result) in results {
        assert_eq!(result.is_err(), key == "k3", "{key}");
    }

    // A run through the batcher decides as the serial engine does. The flaky blob's first
    // writes fail inside their batches: only it is sent again.
    let (source, serial_dest) = planted(1_200);
    let (_, batched_dest) = planted(1_200);
    let serial = go(&job("run", false, 1), &source, &serial_dest);
    let batched = BatchedMem {
        inner: &batched_dest,
        batcher: Batcher::new(2, 8, PUT_MANY_BYTES),
        sent: Mutex::new(HashMap::new()),
    };
    let report = run(&Run {
        job: &job("run", false, 64),
        source: &source,
        dest: &batched,
        spool: &MemSpool,
        clock: &Fixed,
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    let report = Report {
        timings: None,
        ..report
    };
    assert_eq!(serial, report);
    assert_eq!(serial_dest.lines("run"), batched_dest.lines("run"));
    assert_eq!(
        stored(&serial_dest, "blobs/"),
        stored(&batched_dest, "blobs/")
    );
    let flaky = blob_key(&metrics(b"flaky blob\n").sha256);
    let sent = batched.sent.lock().unwrap();
    assert!(sent[&flaky] > 1);
    assert!(sent.len() > 100);
    assert!(
        sent.iter().all(|(k, n)| *k == flaky || *n == 1),
        "a write that succeeded is never sent again"
    );
}

/// Counts the opens in progress at once: each waits until `target` are in progress together, or
/// `wait` passes, once, so the peak shows how many reads the engine runs at once.
struct Crowd<'a> {
    inner: &'a MemSource,
    target: usize,
    wait: std::time::Duration,
    /// Opens in progress, the most at once, and whether the meeting is over.
    now: Mutex<(usize, usize, bool)>,
    met: std::sync::Condvar,
}

impl Source for Crowd<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        let mut now = self.now.lock().unwrap();
        now.0 += 1;
        now.1 = now.1.max(now.0);
        if now.0 >= self.target {
            now.2 = true;
            self.met.notify_all();
        }
        let deadline = std::time::Instant::now() + self.wait;
        while !now.2 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                // Once is enough: the rest of the run goes at full speed.
                now.2 = true;
                self.met.notify_all();
                break;
            }
            now = self.met.wait_timeout(now, left).unwrap().0;
        }
        now.0 -= 1;
        drop(now);
        self.inner.open(key)
    }
}

/// docs/plans/ingest-fast-small.md, slice 2b: a job of 4 threads reads 16 small objects at once
/// (latency bound: they need no more CPU or memory), but still no more than 4 over
/// `SMALL_BYTES`; the report and the blobs stored are the serial engine's.
#[test]
fn ingest_small_objects_use_extra_workers_and_big_ones_do_not() {
    use pigeon_ingest::engine::{SMALL_BYTES, workers};
    assert_eq!(workers(1), 1);
    assert_eq!(workers(4), 16);
    assert_eq!(workers(64), 256);
    assert_eq!(workers(256), 256);
    // Small ones meet 16 at once; big ones wait a moment for a fifth that never comes.
    for (count, size, target, wait_ms, peak) in [
        (64, 2_000, 16, 2_000, 16),
        (16, SMALL_BYTES as usize + 1, 5, 300, 4),
    ] {
        let objs: BTreeMap<String, Vec<u8>> = (0..count)
            .map(|i| {
                let mut body = vec![b'x'; size];
                body[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (format!("s/{i:04}"), body)
            })
            .collect();
        let inner = MemSource {
            objs,
            page: 1000,
            jitter_us: 0,
        };
        let crowd = Crowd {
            inner: &inner,
            target,
            wait: std::time::Duration::from_millis(wait_ms),
            now: Mutex::new((0, 0, false)),
            met: std::sync::Condvar::new(),
        };
        let parallel = MemDest::default();
        let report = go(&job("burst", false, 4), &crowd, &parallel);
        assert_eq!(crowd.now.lock().unwrap().1, peak, "objects of {size} bytes");
        let serial = MemDest::default();
        let alone = go(&job("burst", false, 1), &inner, &serial);
        assert_eq!(report.counters.listed, count as u64);
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::to_value(&alone).unwrap()
        );
        assert_eq!(stored(&parallel, "blobs/"), stored(&serial, "blobs/"));
    }
}

/// A change another request makes to a [`MemSlot`].
type SlotHook = Box<dyn FnOnce(&MemSlot)>;

/// One multipart slot in memory, as the Data Worker keeps it in D1 and R2: the row (with
/// compare-and-swap on its text), the object at the key and the uploads made. Every call yields
/// once, so two starts joined on one thread interleave.
#[derive(Default)]
struct MemSlot {
    row: std::cell::RefCell<Option<String>>,
    /// The object at the key: size, `sha256` and `write-id`.
    object: std::cell::RefCell<Option<(u64, String, String)>>,
    /// Upload ID, its write ID, and whether it was aborted.
    uploads: std::cell::RefCell<Vec<(String, String, bool)>>,
    fail_create: std::cell::Cell<bool>,
    /// Runs inside `create`: another request changing the row meanwhile.
    during_create: std::cell::RefCell<Option<SlotHook>>,
}

async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|_| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            std::task::Poll::Pending
        }
    })
    .await
}

impl pigeon_ingest::immutable_multipart::Slot for MemSlot {
    type Error = String;
    async fn load(
        &self,
    ) -> Result<Option<(String, pigeon_ingest::immutable_multipart::Saved)>, String> {
        yield_once().await;
        Ok(self
            .row
            .borrow()
            .clone()
            .map(|raw| (raw.clone(), serde_json::from_str(&raw).unwrap())))
    }
    async fn insert(&self, body: &str) -> Result<bool, String> {
        yield_once().await;
        let mut row = self.row.borrow_mut();
        if row.is_some() {
            return Ok(false);
        }
        *row = Some(body.into());
        Ok(true)
    }
    async fn replace(&self, previous: &str, next: &str) -> Result<bool, String> {
        yield_once().await;
        let mut row = self.row.borrow_mut();
        if row.as_deref() != Some(previous) {
            return Ok(false);
        }
        *row = Some(next.into());
        Ok(true)
    }
    async fn remove(&self, previous: &str) -> Result<(), String> {
        yield_once().await;
        let mut row = self.row.borrow_mut();
        if row.as_deref() == Some(previous) {
            *row = None;
        }
        Ok(())
    }
    async fn head(
        &self,
        write: &pigeon_ingest::immutable_multipart::Write,
    ) -> Result<pigeon_ingest::immutable_multipart::Reconciliation, String> {
        yield_once().await;
        let object = self.object.borrow();
        Ok(pigeon_ingest::immutable_multipart::reconcile(
            write,
            object
                .as_ref()
                .map(|(size, sha, id)| (*size, Some(sha.as_str()), Some(id.as_str()))),
        ))
    }
    async fn create(
        &self,
        write: &pigeon_ingest::immutable_multipart::Write,
    ) -> Result<String, String> {
        yield_once().await;
        if self.fail_create.get() {
            return Err("R2 unavailable".into());
        }
        let hook = self.during_create.borrow_mut().take();
        if let Some(hook) = hook {
            hook(self);
        }
        let mut uploads = self.uploads.borrow_mut();
        let id = format!("upload-{}", uploads.len() + 1);
        uploads.push((id.clone(), write.write_id.clone(), false));
        Ok(id)
    }
    async fn abort(
        &self,
        _write: &pigeon_ingest::immutable_multipart::Write,
        id: &str,
    ) -> Result<(), String> {
        yield_once().await;
        for upload in self.uploads.borrow_mut().iter_mut() {
            if upload.0 == id {
                upload.2 = true;
            }
        }
        Ok(())
    }
}

impl MemSlot {
    fn saved(&self) -> Option<pigeon_ingest::immutable_multipart::Saved> {
        self.row
            .borrow()
            .as_deref()
            .map(|raw| serde_json::from_str(raw).unwrap())
    }
    /// Uploads not aborted.
    fn live_uploads(&self) -> Vec<String> {
        self.uploads
            .borrow()
            .iter()
            .filter(|u| !u.2)
            .map(|u| u.0.clone())
            .collect()
    }
    fn starting(write: pigeon_ingest::immutable_multipart::Write, since_ms: u64) -> Self {
        let slot = Self::default();
        *slot.row.borrow_mut() = Some(
            pigeon_ingest::immutable_multipart::Saved::Starting {
                write,
                since_ms: Some(since_ms),
            }
            .encode(),
        );
        slot
    }
}

/// docs/plans/ingest-fast-small.md, slice 1: a `multipart-start` that finds its slot left
/// starting by an earlier request that died (live: 5 large files of an 8-shard home-a
/// run failed with "upload initiation unresolved") waits out the lease, then reclaims it; two
/// concurrent starts never both initiate; a failed charge or upload creation frees the slot.
#[test]
fn ingest_multipart_start_reclaims_a_stuck_initiation() {
    use pigeon_ingest::immutable_multipart::{
        PART_BYTES, STARTING_LEASE_MS, STARTING_PAUSES_MS, Saved, Started, Write,
        initiation_pending, start,
    };
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(out) = f.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }
    fn pending(started: &Started) -> bool {
        let (status, state) = started.reply();
        initiation_pending(
            status,
            &serde_json::to_vec(&serde_json::json!({ "state": state })).unwrap(),
        )
    }
    let sha = "e".repeat(64);
    let key = blob_key(&sha);
    let size = 3 * PART_BYTES + 5;
    let write = |id: char| Write::new(&key, size, id.to_string().repeat(64)).unwrap();
    let charges = std::cell::Cell::new(0);
    let reserve = |n: u64| {
        assert_eq!(n, size);
        charges.set(charges.get() + 1);
        async { Ok::<_, String>(true) }
    };
    let t0 = 1_800_000_000_000_u64;
    let later = t0 + STARTING_LEASE_MS;

    // A start that died after its insert (timed out; its upload, if any, has no ID anyone
    // holds) leaves the slot starting.
    let slot = MemSlot::starting(write('a'), t0);
    slot.uploads
        .borrow_mut()
        .push(("orphan".into(), "a".repeat(64), false));
    // Its retry within the lease is asked to wait, as a pending initiation the runner retries.
    let early = block_on(start(&slot, write('b'), t0 + 1_000, reserve)).unwrap();
    assert_eq!(early, Started::InProgress);
    assert!(pending(&early));
    assert_eq!(charges.get(), 0);
    // The runner waits past the lease before its last try.
    assert!(STARTING_PAUSES_MS.iter().sum::<u64>() > STARTING_LEASE_MS + 10_000);
    // After the lease the retry reclaims the slot and opens a new upload, keeping the earlier
    // write identity; it is charged again (failed writes are charged too).
    assert_eq!(
        block_on(start(&slot, write('b'), later, reserve)).unwrap(),
        Started::Open
    );
    assert_eq!(charges.get(), 1);
    let Some(Saved::Open { id, checkpoint }) = slot.saved() else {
        panic!("the slot is open")
    };
    assert_eq!(id, "upload-2");
    assert_eq!(checkpoint.write.write_id, "a".repeat(64));
    // A further retry answers the same open upload, making nothing.
    assert_eq!(
        block_on(start(&slot, write('c'), later + STARTING_LEASE_MS, reserve)).unwrap(),
        Started::Open
    );
    assert_eq!(slot.uploads.borrow().len(), 2);
    assert_eq!(charges.get(), 1);

    // A row from before the lease (no time) is reclaimable at once.
    let slot = MemSlot::default();
    *slot.row.borrow_mut() = Some(
        serde_json::json!({
            "state": "starting",
            "write": { "size": size, "sha256": sha, "write_id": "a".repeat(64) },
        })
        .to_string(),
    );
    assert_eq!(
        block_on(start(&slot, write('b'), t0, reserve)).unwrap(),
        Started::Open
    );

    // A stale slot whose object R2 holds: ours is answered published, another's as existing.
    for (object_id, expected) in [('a', Started::Published), ('z', Started::Exists)] {
        let slot = MemSlot::starting(write('a'), t0);
        *slot.object.borrow_mut() = Some((size, sha.clone(), object_id.to_string().repeat(64)));
        let started = block_on(start(&slot, write('b'), later, reserve)).unwrap();
        assert_eq!(started, expected);
        assert!(slot.uploads.borrow().is_empty(), "nothing made again");
        assert!(matches!(
            (slot.saved(), &expected),
            (Some(Saved::Published { .. }), Started::Published)
                | (Some(Saved::Closed { .. }), Started::Exists)
        ));
    }

    // Two concurrent starts of a fresh slot: exactly one initiates, the other is asked to wait.
    let sorted = |a: Result<Started, String>, b: Result<Started, String>| {
        let mut answers = [a.unwrap(), b.unwrap()];
        answers.sort_by_key(|s| format!("{s:?}"));
        answers
    };
    let slot = MemSlot::default();
    let (a, b) = block_on(futures_util::future::join(
        start(&slot, write('a'), t0, reserve),
        start(&slot, write('b'), t0, reserve),
    ));
    assert_eq!(sorted(a, b), [Started::InProgress, Started::Open]);
    assert_eq!(slot.live_uploads(), ["upload-1"]);

    // Two concurrent reclaims of a stale slot: exactly one initiates.
    let slot = MemSlot::starting(write('a'), t0);
    let (a, b) = block_on(futures_util::future::join(
        start(&slot, write('b'), later, reserve),
        start(&slot, write('c'), later, reserve),
    ));
    assert_eq!(sorted(a, b), [Started::InProgress, Started::Open]);
    assert_eq!(slot.uploads.borrow().len(), 1);

    // The original start, still running, loses its row to a reclaim: it cancels its own upload
    // and asks for the same request again.
    let slot = MemSlot::default();
    let reclaimed = Saved::Starting {
        write: write('a'),
        since_ms: Some(later),
    }
    .encode();
    *slot.during_create.borrow_mut() = Some(Box::new(move |slot: &MemSlot| {
        *slot.row.borrow_mut() = Some(reclaimed);
    }));
    let lost = block_on(start(&slot, write('a'), t0, reserve)).unwrap();
    assert_eq!(lost, Started::Superseded);
    assert!(pending(&lost));
    assert!(
        slot.live_uploads().is_empty(),
        "the loser's upload is aborted"
    );

    // A failed upload creation frees the slot: the next try initiates at once.
    let slot = MemSlot::default();
    slot.fail_create.set(true);
    assert!(block_on(start(&slot, write('a'), t0, reserve)).is_err());
    assert!(slot.saved().is_none());
    slot.fail_create.set(false);
    assert_eq!(
        block_on(start(&slot, write('a'), t0 + 1, reserve)).unwrap(),
        Started::Open
    );

    // So does a budget charge that failed (D1 busy past its retries) or refused.
    let slot = MemSlot::default();
    let busy = |_| async { Err::<bool, _>("D1 busy".to_string()) };
    assert!(block_on(start(&slot, write('a'), t0, busy)).is_err());
    assert!(slot.saved().is_none());
    let refused = |_| async { Ok::<_, String>(false) };
    assert_eq!(
        block_on(start(&slot, write('a'), t0, refused)).unwrap(),
        Started::Budget
    );
    assert!(slot.saved().is_none() && slot.uploads.borrow().is_empty());

    // Other refusals are not pending initiations.
    assert!(!initiation_pending(409, br#"{"state":"upload closed"}"#));
    assert!(!initiation_pending(
        412,
        br#"{"state":"upload initiation unresolved"}"#
    ));
}

// ---- archives (docs/plans/ingest-archives.md) ----

/// A zip holding `files`, each stored (not deflated) when its flag is false.
fn zip_with(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data, deflate) in files {
        let method = if *deflate {
            zip::CompressionMethod::Deflated
        } else {
            zip::CompressionMethod::Stored
        };
        w.start_file(
            *name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A minimal Office Open XML file: `[Content_Types].xml` and the main part `main`.
fn office(main: &str, text: &str) -> Vec<u8> {
    zip_with(&[
        ("[Content_Types].xml", b"<Types/>", true),
        ("_rels/.rels", b"<Relationships/>", true),
        (main, text.as_bytes(), true),
    ])
}

/// A minimal OpenDocument or EPUB file: a first, stored member `mimetype`.
fn mimetyped(mime: &str, text: &str) -> Vec<u8> {
    zip_with(&[
        ("mimetype", mime.as_bytes(), false),
        ("META-INF/container.xml", b"<container/>", true),
        ("content.xml", text.as_bytes(), true),
    ])
}

/// Document and package formats are recognised by content, with weak signatures needing the
/// format's extension; a name alone is never enough.
#[test]
fn ingest_classifies_document_containers_by_content_and_name() {
    use pigeon_ingest::archive::{Container, classify};
    let c = |bytes: &[u8], name: &str| classify(Cursor::new(bytes.to_vec()), name);
    let docx = office("word/document.xml", "hello");
    let got = c(&docx, "a/Report.DOCX").unwrap();
    assert_eq!(got.container, Container::Office);
    assert!(got.document);
    assert_eq!(
        got.mime.as_deref(),
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    );
    // Misnamed: still an Office document, its type from the main part.
    let got = c(&office("xl/workbook.xml", "1"), "export.zip").unwrap();
    assert_eq!(
        got.mime.as_deref(),
        Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
    );
    assert_eq!(
        c(&docx, "t.dotm").unwrap().mime.as_deref(),
        Some("application/vnd.ms-word.template.macroenabled.12")
    );
    let nupkg = c(&office("x.nuspec", "<package/>"), "lib.nupkg").unwrap();
    assert_eq!(nupkg.container, Container::Office);
    assert!(!nupkg.document, "a package, not a document");
    for (mime, name) in [
        ("application/epub+zip", "book.epub"),
        ("application/vnd.oasis.opendocument.text", "letter.odt"),
        (
            "application/vnd.oasis.opendocument.spreadsheet",
            "misnamed.zip",
        ),
    ] {
        let got = c(&mimetyped(mime, "x"), name).unwrap();
        assert_eq!(got.container, Container::OpenDocument, "{name}");
        assert_eq!(got.mime.as_deref(), Some(mime));
    }
    // A first member `mimetype` that holds no media type is an ordinary zip.
    assert!(c(&mimetyped("hello world", "x"), "a.zip").is_none());
    let pages = zip_with(&[("Index/Document.iwa", b"iwa", true)]);
    assert_eq!(c(&pages, "a.zip").unwrap().container, Container::Iwork);
    let jar = zip_with(&[
        ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n", true),
        ("a/B.class", b"\xca\xfe\xba\xbe", true),
    ]);
    assert_eq!(c(&jar, "x.jar").unwrap().container, Container::Java);
    assert_eq!(c(&jar, "x.war").unwrap().container, Container::Java);
    assert!(
        c(&jar, "x.zip").is_none(),
        "a weak signature needs its name"
    );
    let apk = zip_with(&[("AndroidManifest.xml", b"\x03\x00", true)]);
    assert_eq!(c(&apk, "app.apk").unwrap().container, Container::Android);
    assert!(c(&apk, "app.zip").is_none());
    let ipa = zip_with(&[("Payload/App.app/Info.plist", b"<plist/>", true)]);
    assert_eq!(c(&ipa, "App.ipa").unwrap().container, Container::Ios);
    let whl = zip_with(&[("pkg-1.0.dist-info/WHEEL", b"Wheel-Version: 1.0", true)]);
    assert_eq!(
        c(&whl, "pkg-1.0-py3-none-any.whl").unwrap().container,
        Container::Wheel
    );
    let xpi = zip_with(&[("manifest.json", b"{}", true)]);
    assert_eq!(c(&xpi, "ext.xpi").unwrap().container, Container::Browser);
    assert!(c(&xpi, "site.zip").is_none());
    // A real zip renamed as a document is an ordinary zip, to be opened.
    let plain = zip_with(&[("photo.jpg", b"\xff\xd8\xff jpeg", true)]);
    for name in [
        "a.docx", "a.xlsx", "a.epub", "a.jar", "a.pages", "a.apk", "a.zip",
    ] {
        assert!(c(&plain, name).is_none(), "{name}");
    }
    // An unreadable directory is no container: the engine finds it unreadable as before.
    assert!(c(b"PK\x03\x04 not really", "a.docx").is_none());
}

/// Office, OpenDocument and EPUB files and other document containers are stored whole and never
/// opened, with flag `not_opened` and a `document_container` note, and are not counted as
/// archives left unopened; a misnamed document is kept whole and a real zip renamed `.docx` is
/// opened, at the top level and inside an archive; both engines agree.
#[test]
fn ingest_keeps_document_containers_whole() {
    use pigeon_ingest::archive::{Container, Flag, NotOpenedReason};
    use pigeon_ingest::metrics::Kind;
    let docx = office("word/document.xml", "the report");
    let xlsx = office("xl/workbook.xml", "the sheet");
    let epub = mimetyped("application/epub+zip", "the book");
    let misnamed = office("ppt/presentation.xml", "the slides");
    let renamed = zip_with(&[("inside-renamed.txt", b"renamed member\n", true)]);
    let jar = zip_with(&[("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n", true)]);
    let nested_doc = office("word/document.xml", "nested report");
    let backup = zip_with(&[
        ("docs/nested.docx", &nested_doc, false),
        ("docs/photo.txt", b"backup member\n", true),
    ]);
    let mut objs = BTreeMap::new();
    objs.insert("a/report.docx".to_string(), docx.clone());
    objs.insert("b/sheet.xlsx".to_string(), xlsx.clone());
    objs.insert("c/book.epub".to_string(), epub.clone());
    objs.insert("d/slides-misnamed.zip".to_string(), misnamed.clone());
    objs.insert("e/renamed.docx".to_string(), renamed.clone());
    objs.insert("f/tool.jar".to_string(), jar.clone());
    objs.insert("g/backup.zip".to_string(), backup.clone());
    objs.insert("h/again.docx".to_string(), docx.clone());
    let source = MemSource {
        objs,
        page: 3,
        jitter_us: 50,
    };
    let mut first: Option<(Report, Vec<ManifestLine>)> = None;
    for threads in [1, 16] {
        let dest = MemDest::default();
        let report = go(&job("docs", false, threads), &source, &dest);
        let lines = dest.lines("docs");
        let top = |k: &str| {
            lines
                .iter()
                .find(|l| l.origin.key == k && l.member.is_none())
                .unwrap()
                .clone()
        };
        let kept = |l: &ManifestLine, format: Container| {
            assert_eq!(l.flags, vec![Flag::NotOpened], "{}", l.origin.key);
            let note = l.not_opened.expect("a document container note");
            assert_eq!(note.reason, NotOpenedReason::DocumentContainer);
            assert_eq!(note.format, format);
            assert!(
                lines
                    .iter()
                    .all(|m| m.member.as_ref().map(|m| &m.parent_sha256) != Some(&l.sha256)),
                "{} is not opened",
                l.origin.key
            );
        };
        for (key, bytes, format) in [
            ("a/report.docx", &docx, Container::Office),
            ("b/sheet.xlsx", &xlsx, Container::Office),
            ("c/book.epub", &epub, Container::OpenDocument),
            ("d/slides-misnamed.zip", &misnamed, Container::Office),
            ("f/tool.jar", &jar, Container::Java),
        ] {
            let l = top(key);
            kept(&l, format);
            assert_eq!(l.verdict, Verdict::Upload, "{key}");
            // Stored whole: the exact bytes at the blob key.
            assert_eq!(
                dest.get(&blob_key(&l.sha256)).as_ref(),
                Some(bytes),
                "{key}"
            );
        }
        let d = top("a/report.docx");
        assert_eq!(d.kind, Kind::Document);
        assert_eq!(
            d.mime,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(top("c/book.epub").mime, "application/epub+zip");
        assert_eq!(top("f/tool.jar").kind, Kind::Archive);
        // A duplicate of a document container is still marked.
        let again = top("h/again.docx");
        assert_eq!(again.verdict, Verdict::Duplicate);
        kept(&again, Container::Office);
        // A real zip renamed `.docx` is opened.
        let r = top("e/renamed.docx");
        assert!(r.flags.is_empty() && r.not_opened.is_none());
        assert!(lines.iter().any(|l| {
            l.member
                .as_ref()
                .is_some_and(|m| m.path == "inside-renamed.txt" && m.parent_sha256 == r.sha256)
        }));
        // Inside an archive: the nested document is a member, kept whole.
        let nested = lines
            .iter()
            .find(|l| {
                l.member
                    .as_ref()
                    .is_some_and(|m| m.path == "docs/nested.docx")
            })
            .unwrap();
        kept(nested, Container::Office);
        assert_eq!(nested.verdict, Verdict::Upload);
        assert_eq!(
            dest.get(&blob_key(&nested.sha256)),
            Some(nested_doc.clone())
        );
        assert!(lines.iter().any(|l| {
            l.member
                .as_ref()
                .is_some_and(|m| m.path == "docs/photo.txt")
        }));
        let c = &report.counters;
        assert_eq!(c.archives_opened, 2, "the renamed zip and the backup");
        assert_eq!(c.containers_kept, 7);
        assert_eq!(c.archives_not_opened, 0, "documents are not a problem");
        assert!(report.not_opened.is_empty());
        assert_eq!(c.failed, 0);
        match &first {
            None => first = Some((report, lines)),
            Some((r0, l0)) => {
                assert_eq!(r0, &report, "the engines agree");
                assert_eq!(l0, &lines);
            }
        }
    }
}

/// `n` bytes that do not compress, from `seed`.
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A zip whose first member is marked encrypted (bit 0 set by hand in the central directory).
fn encrypted_zip() -> Vec<u8> {
    let mut enc = zip_with(&[
        ("secret.txt", b"classified\n", false),
        ("open.txt", b"open member\n", false),
    ]);
    let cd = enc.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    enc[cd + 8] |= 1;
    enc
}

/// A zip holding a symlink, a directory and a file.
fn symlink_zip() -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let o = SimpleFileOptions::default();
    w.add_symlink("link", "target.txt", o).unwrap();
    w.add_directory("empty-dir/", o).unwrap();
    w.start_file("target.txt", o).unwrap();
    w.write_all(b"symlink target\n").unwrap();
    w.finish().unwrap().into_inner()
}

/// Archives with every kind of member: duplicates within an archive and against loose files
/// listed before and after it, nested zips past the depth limit, an encrypted member, a
/// symlink, an unsafe path, a document, a gzip, a member R2 holds, a conflict, a member whose
/// first upload fails, a large member, an unreadable nested zip, a bomb, an archive with too
/// many entries, an archive R2 holds, and a listed copy of a nested zip; with objects after.
/// The large member only when `big` (it is slow to deflate in a debug build).
fn archive_planted(big: bool) -> MemSource {
    let deep3 = zip_with(&[("level3.txt", b"three levels down\n", true)]);
    let deep2 = zip_with(&[
        ("level2.txt", b"two levels down\n", true),
        ("deep3.zip", &deep3, false),
    ]);
    let inner = zip_with(&[
        ("inner-a.txt", b"inner a\n", true),
        ("deep2.zip", &deep2, false),
        ("loose-dup.txt", b"a loose file\n", true),
        ("bad.zip", b"PK\x03\x04 not a zip at all", false),
    ]);
    let doc = office("word/document.xml", "a document in a backup");
    // Over one multipart part inflated, about half that deflated (a ratio far under the bomb
    // limit), so a run taking 12 MiB reads the backup and skips this member.
    let big_bytes = if big {
        let mut b = noise(7, 8 << 20);
        b.resize(pigeon_ingest::engine::LARGE_BYTES as usize + 100, 0);
        b
    } else {
        b"small stand-in\n".to_vec()
    };
    let enc = encrypted_zip();
    let links = symlink_zip();
    let mut members: Vec<(String, Vec<u8>, bool)> = vec![
        ("docs/a.txt".into(), b"member a\n".to_vec(), true),
        ("docs/a-again.txt".into(), b"member a\n".to_vec(), true),
        ("docs/loose.txt".into(), b"a loose file\n".to_vec(), true),
        (
            "docs/later.txt".into(),
            b"listed later too\n".to_vec(),
            true,
        ),
        ("../evil.txt".into(), b"unsafe path\n".to_vec(), true),
        ("inner.zip".into(), inner.clone(), false),
        ("enc.zip".into(), enc, false),
        ("links.zip".into(), links, false),
        ("report.docx".into(), doc, false),
        ("data.gz".into(), b"\x1f\x8b\x08\x00 gzip".to_vec(), false),
        ("known.txt".into(), b"already in r2\n".to_vec(), true),
        ("conflict.bin".into(), b"conflicting\n".to_vec(), true),
        ("flaky.txt".into(), b"flaky member\n".to_vec(), true),
        ("flaky-again.txt".into(), b"flaky member\n".to_vec(), true),
        ("big.bin".into(), big_bytes, true),
    ];
    for i in 0..40 {
        members.push((
            format!("m/{i:02}.txt"),
            format!("member {i}\n").into_bytes(),
            true,
        ));
    }
    let refs: Vec<(&str, &[u8], bool)> = members
        .iter()
        .map(|(n, b, d)| (n.as_str(), b.as_slice(), *d))
        .collect();
    let backup = zip_with(&refs);
    let bomb = zip_with(&[
        ("ok.txt", b"before the bomb\n", true),
        ("zeros.bin", &vec![0u8; 3 << 20], true),
        ("after.txt", b"after the bomb\n", true),
    ]);
    let many_members: Vec<(String, Vec<u8>)> = (0..150)
        .map(|i| (format!("n/{i:03}"), format!("many {i}\n").into_bytes()))
        .collect();
    let many_refs: Vec<(&str, &[u8], bool)> = many_members
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice(), true))
        .collect();
    let many = zip_with(&many_refs);
    let known_zip = zip_with(&[("only-in-known.txt", b"only in the known zip\n", true)]);
    let mut objs = BTreeMap::new();
    objs.insert("a/loose.txt".to_string(), b"a loose file\n".to_vec());
    objs.insert("b/backup.zip".to_string(), backup);
    objs.insert("c/later.txt".to_string(), b"listed later too\n".to_vec());
    objs.insert("c/known.zip".to_string(), known_zip.clone());
    objs.insert("d/bomb.zip".to_string(), bomb);
    objs.insert("e/many.zip".to_string(), many);
    objs.insert("f/inner-copy.zip".to_string(), inner);
    for i in 0..30 {
        objs.insert(format!("g/{i:02}"), format!("after {i}\n").into_bytes());
    }
    MemSource {
        objs,
        page: 4,
        jitter_us: 200,
    }
}

/// R2 for [`archive_planted`]: holding a member's blob and the known zip, a conflicting blob,
/// and failing a member's first upload.
fn archive_dest() -> MemDest {
    let known_zip = zip_with(&[("only-in-known.txt", b"only in the known zip\n", true)]);
    let dest = MemDest::default();
    for bytes in [b"already in r2\n".to_vec(), known_zip] {
        let m = metrics(&bytes);
        dest.objs.lock().unwrap().insert(
            blob_key(&m.sha256),
            (bytes, Some(m.sha256.clone()), Some(m.blake3.clone())),
        );
    }
    let conflict = metrics(b"conflicting\n");
    dest.objs.lock().unwrap().insert(
        blob_key(&conflict.sha256),
        (b"something else".to_vec(), Some("0".repeat(64)), None),
    );
    dest.fail_first
        .lock()
        .unwrap()
        .insert(blob_key(&metrics(b"flaky member\n").sha256), 4);
    dest
}

/// The limits the archive tests run under: nested two deep at most, 120 entries.
fn archive_job(run_id: &str, dry: bool, threads: u32) -> JobSpec {
    let mut j = job(run_id, dry, threads);
    j.limits.max_depth = 2;
    j.limits.max_entries = 120;
    j
}

/// Archive members go through the pool, and the parallel engine still makes the serial engine's
/// every decision: the same counters, flags, lists, manifest lines, checkpoint and stored blobs,
/// for nested zips, the depth limit, a bomb, too many entries, encrypted and symlink members,
/// unsafe paths, members too large for the run, duplicates within an archive and against loose
/// files, a failing member upload, live and dry.
#[test]
fn ingest_archives_match_the_serial_engine() {
    use pigeon_ingest::archive::Flag;
    for (dry, skip_over) in [(false, None), (true, None), (false, Some(12 << 20))] {
        let big = skip_over.is_some();
        let source = archive_planted(big);
        let serial_dest = archive_dest();
        let mut j = archive_job("arch", dry, 1);
        j.skip_over = skip_over;
        let serial = go(&j, &source, &serial_dest);
        let lines = serial_dest.lines("arch");
        let engines: &[u32] = if big { &[16] } else { &[2, 5, 64] };
        for &threads in engines {
            let dest = archive_dest();
            j.threads = threads;
            let parallel = go(&j, &source, &dest);
            let case = format!("dry {dry}, skip_over {skip_over:?}, threads {threads}");
            assert_eq!(serial, parallel, "{case}");
            assert_eq!(lines, dest.lines("arch"), "{case}");
            assert_eq!(serial_dest.part_keys("arch"), dest.part_keys("arch"));
            assert_eq!(
                serial_dest.get(&checkpoint_key("arch")),
                dest.get(&checkpoint_key("arch")),
                "{case}"
            );
            assert_eq!(
                stored(&serial_dest, "blobs/"),
                stored(&dest, "blobs/"),
                "{case}"
            );
            assert_eq!(
                stored(&serial_dest, "quarantine/"),
                stored(&dest, "quarantine/"),
                "{case}"
            );
        }

        // The scenarios are all there.
        let flag = |f: Flag| {
            serial
                .flags
                .iter()
                .find(|(g, _)| *g == f)
                .map_or(0, |(_, n)| *n)
        };
        for f in [
            Flag::Encrypted,
            Flag::Symlink,
            Flag::UnsafePath,
            Flag::BombSuspect,
            Flag::TooManyEntries,
            Flag::DepthLimit,
            Flag::Unreadable,
            Flag::NotOpened,
        ] {
            assert!(flag(f) >= 1, "{f:?} in {:?}", serial.flags);
        }
        let member = |path: &str| {
            lines
                .iter()
                .find(|l| l.member.as_ref().is_some_and(|m| m.path == path))
                .unwrap_or_else(|| panic!("{path}"))
                .clone()
        };
        let top = |key: &str| {
            lines
                .iter()
                .find(|l| l.origin.key == key && l.member.is_none())
                .unwrap()
                .clone()
        };
        assert_eq!(member("docs/a-again.txt").reason, Reason::SeenInRun);
        assert_eq!(member("docs/loose.txt").reason, Reason::SeenInRun);
        assert_eq!(top("c/later.txt").reason, Reason::SeenInRun);
        assert_eq!(member("known.txt").reason, Reason::InR2);
        assert_eq!(member("conflict.bin").verdict, Verdict::Conflict);
        assert_eq!(member("level2.txt").member.unwrap().depth, 3);
        assert!(member("deep3.zip").flags.contains(&Flag::DepthLimit));
        assert!(member("bad.zip").flags.contains(&Flag::Unreadable));
        assert!(member("data.gz").flags.contains(&Flag::NotOpened));
        assert!(
            lines
                .iter()
                .all(|l| l.member.as_ref().is_none_or(|m| m.path != "level3.txt")),
            "past the depth limit"
        );
        assert!(top("d/bomb.zip").flags.contains(&Flag::BombSuspect));
        assert!(top("e/many.zip").flags.contains(&Flag::TooManyEntries));
        assert_eq!(top("c/known.zip").reason, Reason::InR2);
        assert_eq!(top("f/inner-copy.zip").reason, Reason::SeenInRun);
        let not_opened_parent = |sha: &str| {
            lines
                .iter()
                .filter(|l| l.member.as_ref().is_some_and(|m| m.parent_sha256 == sha))
                .count()
        };
        assert_eq!(not_opened_parent(&top("c/known.zip").sha256), 0);
        assert_eq!(serial.counters.archives_opened, 7, "{:?}", serial.counters);
        let big = member("big.bin");
        match skip_over {
            Some(_) => {
                assert_eq!(big.verdict, Verdict::Skipped);
                assert!(big.flags.contains(&Flag::TooLarge));
                assert!(big.size > pigeon_ingest::engine::LARGE_BYTES);
            }
            None if dry => assert_eq!(big.verdict, Verdict::WouldUpload),
            None => {
                assert_eq!(big.verdict, Verdict::Upload);
                assert_eq!(member("flaky.txt").verdict, Verdict::Failed);
                assert_eq!(member("flaky-again.txt").verdict, Verdict::Upload);
            }
        }
    }
}

/// R2 in memory whose blob uploads take a few milliseconds, counting how many run at once and
/// how many objects listed after the archive were read before its last member was uploaded.
struct Slow {
    dest: MemDest,
    now: AtomicU64,
    most: AtomicU64,
    /// Blob keys of the archive's members.
    members: HashMap<String, ()>,
    /// The `z/` objects read so far, and when the last member upload began.
    after_read: Arc<AtomicU64>,
    after_read_at_last_member: AtomicU64,
    members_done: AtomicU64,
}

impl Dest for Slow {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.dest.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(4));
        let out = self.dest.put_blob(key, body, size, m);
        self.now.fetch_sub(1, Ordering::SeqCst);
        if self.members.contains_key(key) {
            let done = self.members_done.fetch_add(1, Ordering::SeqCst) + 1;
            if done == self.members.len() as u64 {
                self.after_read_at_last_member
                    .store(self.after_read.load(Ordering::SeqCst), Ordering::SeqCst);
            }
        }
        out
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.dest.head_many(keys)
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        self.dest.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.dest.get_object(key)
    }
}

/// Counts the `z/` objects read.
struct Counting<'a> {
    inner: &'a MemSource,
    after_read: Arc<AtomicU64>,
}

impl Source for Counting<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if key.starts_with("z/") {
            self.after_read.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.open(key)
    }
}

/// A backup zip of 300 members, then 200 objects.
fn big_archive() -> (MemSource, Vec<String>) {
    let members: Vec<(String, Vec<u8>)> = (0..300)
        .map(|i| {
            (
                format!("photos/{i:03}.jpg"),
                format!("photo {i}\n").into_bytes(),
            )
        })
        .collect();
    let keys = members
        .iter()
        .map(|(_, b)| blob_key(&metrics(b).sha256))
        .collect();
    let refs: Vec<(&str, &[u8], bool)> = members
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice(), true))
        .collect();
    let mut objs = BTreeMap::new();
    objs.insert("a/backup.zip".to_string(), zip_with(&refs));
    for i in 0..200 {
        objs.insert(format!("z/{i:03}"), format!("later {i}\n").into_bytes());
    }
    (
        MemSource {
            objs,
            page: 100,
            jitter_us: 0,
        },
        keys,
    )
}

/// A big archive no longer stalls the run: its members' uploads run many at once on the pool
/// (the old engine uploaded them one at a time on the coordinator), the objects listed after it
/// are read while it is unpacked, the archive timings count it, and the result is the serial
/// engine's.
#[test]
fn ingest_big_archive_does_not_stall_the_run() {
    let (inner, member_keys) = big_archive();
    let serial_dest = MemDest::default();
    let serial = go(&job("big", false, 1), &inner, &serial_dest);
    assert_eq!(serial.counters.members, 300);

    let threads = 16;
    let after_read = Arc::new(AtomicU64::new(0));
    let source = Counting {
        inner: &inner,
        after_read: Arc::clone(&after_read),
    };
    let dest = Slow {
        dest: MemDest::default(),
        now: AtomicU64::new(0),
        most: AtomicU64::new(0),
        members: member_keys.into_iter().map(|k| (k, ())).collect(),
        after_read: Arc::clone(&after_read),
        after_read_at_last_member: AtomicU64::new(0),
        members_done: AtomicU64::new(0),
    };
    let mut parallel = run(&Run {
        job: &job("big", false, threads),
        source: &source,
        dest: &dest,
        spool: &MemSpool,
        clock: &Ticking(AtomicU64::new(0)),
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    let t = parallel.timings.take().unwrap();
    let most = dest.most.load(Ordering::SeqCst);
    assert!(most >= 4, "uploads at once: {most}");
    let read_ahead = dest.after_read_at_last_member.load(Ordering::SeqCst);
    assert!(
        read_ahead >= 32,
        "objects after the archive read while it was unpacked: {read_ahead}"
    );
    assert_eq!(t.archive_walk.count, 1);
    assert_eq!(t.archive_walk.bytes, 10 * 8 + 90 * 9 + 200 * 10);
    assert!(t.members_in_flight_max > 1);
    assert!(t.members_in_flight_max <= u64::from(threads) * 4);
    assert_eq!(parallel.counters, serial.counters);
    assert_eq!(serial_dest.lines("big").len(), dest.dest.lines("big").len());
    let strip = |mut ls: Vec<ManifestLine>| {
        for l in &mut ls {
            l.at_ms = 0;
        }
        ls
    };
    assert_eq!(
        strip(serial_dest.lines("big")),
        strip(dest.dest.lines("big"))
    );
    assert_eq!(stored(&serial_dest, "blobs/"), stored(&dest.dest, "blobs/"));
}

/// A stop while an archive is unpacked: no checkpoint passes the archive before all its members
/// are recorded, the run finishes the archive and stops, and a continuation records every
/// object exactly once, in listing order.
#[test]
fn ingest_stop_mid_archive_loses_and_repeats_nothing() {
    let (inner, _) = big_archive();
    let flag = Arc::new(AtomicBool::new(false));
    // Raise the stop once the archive's walk is under way: when the first object after it is
    // read, which happens while its members are decided.
    let stopping = StopAt {
        inner: &inner,
        key: "z/000".into(),
        flag: Arc::clone(&flag),
    };
    let dest = MemDest::default();
    let first = go_until(&job("mid", false, 16), &stopping, &dest, &flag);
    assert_eq!(first.state, pigeon_ingest::manifest::RunState::Stopped);
    let cp: Checkpoint =
        serde_json::from_slice(&dest.get(&checkpoint_key("mid")).unwrap()).unwrap();
    // The archive was finished, members and all, before its key became the watermark.
    let lines = dest.lines("mid");
    if cp.after_key.as_deref() >= Some("a/backup.zip") {
        assert_eq!(
            lines.iter().filter(|l| l.member.is_some()).count(),
            300,
            "all members recorded"
        );
    } else {
        assert!(lines.is_empty());
    }
    let again = go(&job("mid", false, 16), &inner, &dest);
    assert_eq!(again.state, pigeon_ingest::manifest::RunState::Done);
    let lines = dest.lines("mid");
    let tops: Vec<String> = lines
        .iter()
        .filter(|l| l.member.is_none())
        .map(|l| l.origin.key.clone())
        .collect();
    let want: Vec<String> = inner.objs.keys().cloned().collect();
    assert_eq!(tops, want, "every object once, in listing order");
    assert_eq!(lines.iter().filter(|l| l.member.is_some()).count(), 300);
    assert_eq!(again.counters.failed, 0);
}

/// Checkpoints written while an archive's members are uploading never pass the archive.
#[test]
fn ingest_checkpoint_never_passes_an_unfinished_archive() {
    let (inner, member_keys) = big_archive();
    // Small parts, so checkpoints are written all through the run.
    struct Watch {
        dest: MemDest,
        members: Vec<String>,
        passed: Mutex<Vec<String>>,
    }
    impl Dest for Watch {
        fn head(&self, key: &str) -> Result<Option<Head>, Error> {
            self.dest.head(key)
        }
        fn put_blob(
            &self,
            key: &str,
            body: &mut dyn Read,
            size: u64,
            m: &Metrics,
        ) -> Result<(), Error> {
            std::thread::sleep(std::time::Duration::from_millis(1));
            self.dest.put_blob(key, body, size, m)
        }
        fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
            self.dest.head_many(keys)
        }
        fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
            if key == checkpoint_key("watch") {
                let cp: Checkpoint = serde_json::from_slice(body).unwrap();
                let stored = self
                    .members
                    .iter()
                    .filter(|k| self.dest.get(k).is_some())
                    .count();
                if cp.after_key.as_deref() >= Some("a/backup.zip")
                    && (stored < self.members.len() || cp.counters.members < 300)
                {
                    self.passed.lock().unwrap().push(cp.after_key.unwrap());
                }
            }
            self.dest.put_object(key, body, t)
        }
        fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
            self.dest.get_object(key)
        }
    }
    let dest = Watch {
        dest: MemDest::default(),
        members: member_keys,
        passed: Mutex::new(Vec::new()),
    };
    let flag = Arc::new(AtomicBool::new(false));
    let stopping = StopAt {
        inner: &inner,
        key: "z/000".into(),
        flag: Arc::clone(&flag),
    };
    run(&Run {
        job: &job("watch", false, 16),
        source: &stopping,
        dest: &dest,
        spool: &MemSpool,
        clock: &Fixed,
        stop: &flag,
        watch: None,
    })
    .unwrap();
    assert!(
        dest.passed.lock().unwrap().is_empty(),
        "a checkpoint passed the unfinished archive: {:?}",
        dest.passed.lock().unwrap()
    );
}

/// A named Scaleway connection runs on the Cloudflare Container only when the plan asks for it
/// (docs/plans/scaleway-on-container.md): the same Scaleway S3 source an Instance run reads, a
/// run grant the Data Worker checks against the job, and Scaleway egress in the estimate.
#[test]
fn ingest_scaleway_connection_runs_on_the_container_when_asked() {
    use pigeon_capabilities::ingest::hosts;
    use pigeon_capabilities::ingest::scaleway_source::{RunHost, Source, host_arg};
    use pigeon_ingest::container_job::Start;
    use pigeon_ingest::estimate::{
        Host, SCALEWAY_EGRESS_FREE_GB, SCALEWAY_EGRESS_USD_PER_GB, Throughput, estimate_run,
        read_scaleway_over_internet,
    };
    use pigeon_ingest::source_credentials::{Bound, Reference, RunGrant};
    use serde_json::json;

    // The host: the default is unchanged, and only a Scaleway connection takes the argument.
    assert_eq!(
        host_arg(Some("scaleway"), &json!({})),
        Ok(RunHost::Instance)
    );
    assert_eq!(
        host_arg(Some("scaleway"), &json!({"host": null})),
        Ok(RunHost::Instance)
    );
    assert_eq!(
        host_arg(Some("scaleway"), &json!({"host": "scaleway"})),
        Ok(RunHost::Instance)
    );
    assert_eq!(
        host_arg(Some("scaleway"), &json!({"host": "cloudflare"})),
        Ok(RunHost::Container)
    );
    for provider in [Some("backblaze"), Some("digitalocean"), None] {
        assert_eq!(host_arg(provider, &json!({})), Ok(RunHost::Instance));
        for host in ["cloudflare", "scaleway"] {
            assert!(host_arg(provider, &json!({"host": host})).is_err());
        }
    }
    assert!(host_arg(Some("scaleway"), &json!({"host": "droplet"})).is_err());
    assert!(host_arg(Some("scaleway"), &json!({"host": 1})).is_err());

    // The source: exactly what an Instance run reads, narrowed within the approved prefix.
    let config = Source {
        project: "0474092e-2f42-4b73-885c-f7061da83469".into(),
        region: "fr-par".into(),
        bucket: "approved-source".into(),
        prefix: "transfer/".into(),
    };
    let source = config.bind("home-a", Some("transfer/canary/")).unwrap();
    let account = config.account("home-a");
    let instance_job = hosts::job_spec(&hosts::JobInputs {
        instance: "home-a",
        account: &account,
        bucket: &config.bucket,
        prefix: "transfer/canary/",
        dest_bucket: "home-a-data",
        account_id: "00000000000000000000000000000001",
        dry_run: true,
        keep_archives: true,
        fingerprints: false,
        commit: &"b".repeat(40),
        day: "20261129",
        nonce: 7,
    });
    assert_eq!(source, instance_job.source);
    assert!(matches!(
        &source,
        SourceSpec::S3 { account, endpoint, region, bucket, prefix }
        if account.starts_with("scaleway:") && endpoint == "https://s3.fr-par.scw.cloud"
            && region == "fr-par" && bucket == "approved-source" && prefix == "transfer/canary/"
    ));
    assert_eq!(
        config.bind("home-a", None).unwrap(),
        config.bind("home-a", Some("transfer/")).unwrap()
    );
    assert!(config.bind("home-a", Some("elsewhere/")).is_err());

    // The Container start: the run grant, never a key; the Data Worker checks it against the
    // job's instance, run and prefix.
    let origin = "https://home-a-data.example.workers.dev";
    let mut job = instance_job.clone();
    job.run = "20261129-scw-0123456789abcdef0123456789abcdef".into();
    job.source = source.clone();
    job.threads = 32;
    let mut start: Start = serde_json::from_value(json!({
        "job": job,
        "managed_destination": {"origin": origin, "grant": "write-grant"},
        "managed_source": {"origin": origin, "grant": "read-grant"},
        "report_to_jobs": true,
    }))
    .unwrap();
    let reference = Reference {
        name: "scaleway-approved-source".into(),
        scope: "a".repeat(43),
        generation: "b".repeat(43),
    };
    let grant = RunGrant {
        instance: "home-a".into(),
        run: job.run.clone(),
        reference: reference.clone(),
        prefix: "transfer/canary/".into(),
        keys: None,
        issued_ms: 1,
        expires_ms: 2,
    };
    assert!(start.grants_scaleway_source(&grant));
    let wire = serde_json::to_value(&start).unwrap();
    assert!(wire.get("owned_source").is_none());
    assert!(wire.get("source_keys").is_none());
    for wrong in [
        RunGrant {
            run: "20261129-scw-another".into(),
            ..grant.clone()
        },
        RunGrant {
            prefix: "transfer/".into(),
            ..grant.clone()
        },
        RunGrant {
            instance: "someone-else".into(),
            ..grant.clone()
        },
    ] {
        assert!(!start.grants_scaleway_source(&wrong));
    }
    start.request.source_keys = "AK:SK".into();
    assert!(!start.grants_scaleway_source(&grant));
    start.request.source_keys.clear();
    start.managed_source.as_mut().unwrap().origin = "https://elsewhere.example.workers.dev".into();
    assert!(!start.grants_scaleway_source(&grant));
    start.managed_source.as_mut().unwrap().origin = origin.into();
    start.owned_source = Some(reference.clone());
    assert!(!start.grants_scaleway_source(&grant));
    // Nor does a run grant pass as a Backblaze owned source.
    let bound = Bound {
        reference,
        slot: "INGEST_SRC_example".into(),
        provider: "scaleway".into(),
        owner: Some(config.project.clone()),
        region: "fr-par".into(),
        bucket: "approved-source".into(),
        prefix: "transfer/".into(),
    };
    assert!(!start.owns_backblaze_source(&bound));
    start.owned_source = None;
    let mut b2 = start.clone();
    b2.request.job.source = SourceSpec::S3 {
        account: "backblaze:history".into(),
        endpoint: "https://s3.us-west-004.backblazeb2.com".into(),
        region: "us-west-004".into(),
        bucket: "approved-source".into(),
        prefix: "transfer/canary/".into(),
    };
    assert!(!b2.grants_scaleway_source(&grant));

    // The estimate: a Container's, plus Scaleway egress on every byte read past the allowance.
    let bytes = 500_000_000_000u64;
    let mut estimate = estimate_run(
        Host::Cloudflare,
        bytes,
        100_000,
        0.5,
        &Throughput::new(Host::Cloudflare, 32),
    );
    let before = (estimate.egress_usd, estimate.total_usd);
    read_scaleway_over_internet(&mut estimate);
    let egress = (bytes as f64 / 1e9 - SCALEWAY_EGRESS_FREE_GB) * SCALEWAY_EGRESS_USD_PER_GB;
    assert!((estimate.egress_usd - before.0 - egress).abs() < 1e-6);
    assert!((estimate.total_usd - before.1 - egress).abs() < 1e-6);
    assert_eq!(estimate.host, Host::Cloudflare);
    assert!(!estimate.assumptions.iter().any(|a| a.starts_with("B2 to")));
    assert!(
        estimate
            .assumptions
            .iter()
            .any(|a| a.contains("Scaleway Object Storage egress"))
    );
    assert!(estimate.assumptions.iter().any(|a| a.contains("16 GiB")));
    // Under the allowance, no egress charge.
    let mut small = estimate_run(
        Host::Cloudflare,
        1_000_000_000,
        10,
        1.0,
        &Throughput::new(Host::Cloudflare, 32),
    );
    let egress = small.egress_usd;
    read_scaleway_over_internet(&mut small);
    assert_eq!(small.egress_usd, egress);
}

/// Runs that go silent (docs/plans/ingest-stall.md).
#[path = "ingest_stall.rs"]
mod stall;

/// Spool admission, large failures and failed-run reports (docs/plans/ingest-stall.md).
#[path = "ingest_spool.rs"]
mod spool;

/// Large archives: the budget sized to the archive, too big for scratch, opened again
/// (docs/plans/ingest.md 13.2).
#[path = "ingest_reopen.rs"]
mod reopen;

/// A managed source key may carry C1 controls (Windows-1252 text read as Latin-1: U+0092 for a
/// curly apostrophe) and ASCII controls (macOS's `Icon\r`), which the signed path percent-encodes;
/// a NUL, a dot segment and an over-long key are refused, each with its reason. A grant's prefix
/// still allows no ASCII control.
#[test]
fn managed_source_keys_allow_controls_but_not_dot_segments() {
    use pigeon_ingest::source_credentials::{read_key_refusal, valid_read_path};
    let c1 = "jpg/Avis_de_livraison_pour_l\u{92}article_1.jpg";
    assert!(valid_read_path(c1));
    assert!(valid_read_path("a/\u{80}\u{9f}.txt"));
    assert_eq!(
        pigeon_core::s3::object_path("b", c1),
        "/b/jpg/Avis_de_livraison_pour_l%C2%92article_1.jpg"
    );
    assert_eq!(
        pigeon_core::s3::object_path("b", "Photos/Icon\r"),
        "/b/Photos/Icon%0D"
    );
    for key in [
        c1,
        "a/line\nbreak",
        "Photos/Icon\r",
        "a/del\u{7f}",
        "a/tab\t",
    ] {
        assert_eq!(read_key_refusal(key), None, "{key:?}");
    }
    for (key, code) in [
        ("a/nul\0", "nul_character"),
        ("a/../b", "dot_segment"),
        ("./b", "dot_segment"),
    ] {
        assert_eq!(read_key_refusal(key), Some(code), "{key:?}");
    }
    assert_eq!(read_key_refusal(&"k".repeat(1025)), Some("key_too_long"));
    for refused in ["a/line\nbreak", "a/carriage\rreturn", "a/nul\0", "a/../b"] {
        assert!(!valid_read_path(refused), "{refused:?}");
    }
    assert!(!valid_read_path(&"k".repeat(1025)));
}

mod transform_links {
    //! Linking an original to pigeon-cli's transform output by name (docs/plans/transform-links.md).

    use pigeon_ingest::transform_links::{
        Found, InputKind, Strength, candidates, destination_name, links, sanitize_filename,
        strict_stem, suffixed,
    };

    /// The verified pairs: an original's key (its folders flattened away by `deduplicate`) and the
    /// transform output pigeon-cli wrote for it, as found in the transform buckets.
    const VERIFIED: &[(&str, &str)] = &[
        (
            "poisoned/snapshot/Camera/IMG_0869.MOV",
            "mp4/IMG_0869-e5f20fe8ba318438.mp4",
        ),
        (
            "poisoned/snapshot/dashcam/2025_0419_105516_007965F.MP4",
            "mp4/2025_0419_105516_007965F-ab8bb561834c3f22.mp4",
        ),
        (
            "poisoned/snapshot/Mail/2017-08-11_Delivery_Notification_for_Item_Avis_de_livraison_pour_l\u{92}article_1.BMP",
            "jpg/2017-08-11_Delivery_Notification_for_Item_Avis_de_livraison_pour_l\u{92}article_1-35760027383216d7.jpg",
        ),
    ];

    fn found(bucket: &str, key: &str) -> Found {
        Found {
            bucket: bucket.into(),
            key: key.into(),
            sha256: "ab".repeat(32),
            size: 7,
        }
    }

    /// The verified pairs come out of the derivation as each original's first candidate, and link
    /// exactly.
    #[test]
    fn ingest_transform_links_derive_the_verified_pairs() {
        for (original, output) in VERIFIED {
            let cands = candidates(original);
            assert_eq!(cands[0].key, *output, "{original}");
            assert_eq!(cands[0].suffix, 1);
            let l = links(original, &[found("example-snapshot", output)]);
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].strength, Strength::Exact);
            assert_eq!(l[0].key, *output);
        }
        // pigeon-cli's own spreadsheet case: strict stem, and the single-output name.
        assert_eq!(
            destination_name(
                "source:xlsx/",
                "Budget (Normal, Reduced, Crisis).xlsx",
                InputKind::Xlsx
            ),
            "Budget-Normal-Reduced-Crisis-ee7a9c8a4c2e5342.csv"
        );
        assert_eq!(
            candidates("a/b/Budget (Normal, Reduced, Crisis).xlsx")[0].key,
            "csv/Budget-Normal-Reduced-Crisis-ee7a9c8a4c2e5342.csv"
        );
    }

    /// The kind map: an mp4 is both video and audio, `.jpeg` is a jpg also looked for under its own
    /// folder, unknown and missing extensions have no candidates, and collisions add `-2` to `-5`.
    #[test]
    fn ingest_transform_links_candidates_cover_kinds_folders_and_collisions() {
        let mp4 = candidates("x/clip.mp4");
        assert!(
            mp4.iter()
                .any(|c| c.key.starts_with("mp4/clip-") && c.suffix == 1)
        );
        assert!(
            mp4.iter()
                .any(|c| c.key.starts_with("opus/clip-") && c.suffix == 1)
        );
        // Video and audio read the same folder, so the digest is the same.
        let digest = |k: &str| {
            k.rsplit('-')
                .next()
                .unwrap()
                .split('.')
                .next()
                .unwrap()
                .to_string()
        };
        assert_eq!(digest(&mp4[0].key), digest(&mp4[1].key));
        assert_eq!(mp4.len(), 2 * 5);

        let jpeg = candidates("x/Photo.JPEG");
        let plain: Vec<_> = jpeg.iter().filter(|c| c.suffix == 1).collect();
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[0].source_path, "source:jpg/");
        assert_eq!(plain[1].source_path, "source:jpeg/");
        assert!(
            plain
                .iter()
                .all(|c| c.key.starts_with("jpg/Photo-") && c.key.ends_with(".jpg"))
        );
        assert_eq!(jpeg.len(), 2 * 5);
        let suffixes: Vec<u32> = jpeg.iter().map(|c| c.suffix).collect();
        assert_eq!(suffixes, [1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
        assert_eq!(jpeg[2].relative_path, "Photo-2.JPEG");

        assert_eq!(
            candidates("x/vector.AI")[0].key.split('/').next(),
            Some("svg")
        );
        assert_eq!(candidates("x/notes.markdown")[0].source_path, "source:md/");
        assert_eq!(
            candidates("x/icon.icns")[0].key.split('/').next(),
            Some("png")
        );
        assert!(candidates("x/archive.zip").is_empty());
        assert!(candidates("x/README").is_empty());
        assert!(candidates("x/").is_empty());
        // A key inside a zip is named after the member, as deduplicate named it.
        assert_eq!(
            candidates("x/a.zip!inner/IMG_0869.MOV")[0].key,
            "mp4/IMG_0869-e5f20fe8ba318438.mp4"
        );
    }

    /// pigeon-cli's name helpers, ported exactly.
    #[test]
    fn ingest_transform_links_port_pigeon_cli_name_helpers() {
        assert_eq!(sanitize_filename("/a/b/c.txt"), "c.txt");
        assert_eq!(sanitize_filename(""), "file");
        let long = format!("{}.jpg", "x".repeat(150));
        let cut = sanitize_filename(&long);
        assert_eq!(cut.len(), 100);
        assert!(cut.ends_with(".jpg"));
        // Cut on a character boundary.
        let wide = "é".repeat(80);
        assert!(sanitize_filename(&wide).len() <= 100);
        assert_eq!(strict_stem("A B,C"), "A-B-C");
        assert_eq!(strict_stem("  ,, "), "file");
        assert_eq!(strict_stem("--x--"), "x");
        assert_eq!(suffixed("Photo.JPG", 2), "Photo-2.JPG");
        assert_eq!(suffixed("README", 3), "README-3");
        assert_eq!(suffixed("a.tar.gz", 2), "a.tar-2.gz");
    }

    /// A plain-name hit is exact unless a collision name of it was also written; collision hits are
    /// ambiguous; a hit in each identical bucket links twice.
    #[test]
    fn ingest_transform_links_classify_exact_and_ambiguous() {
        use pigeon_ingest::transform_links::strength;
        let original = "x/IMG_0869.MOV";
        let cands = candidates(original);
        let plain = &cands[0].key;
        let second = &cands.iter().find(|c| c.suffix == 2).unwrap().key;

        let both = links(original, &[found("b2", plain), found("scw", plain)]);
        assert_eq!(both.len(), 2);
        assert!(both.iter().all(|l| l.strength == Strength::Exact));

        let collided = links(original, &[found("b2", plain), found("b2", second)]);
        assert_eq!(collided.len(), 2);
        assert!(collided.iter().all(|l| l.strength == Strength::Ambiguous));

        let only_second = links(original, &[found("b2", second)]);
        assert_eq!(only_second[0].strength, Strength::Ambiguous);
        assert_eq!(strength(&only_second), Some(Strength::Ambiguous));
        assert_eq!(strength(&[]), None);
        // Unrelated keys are ignored.
        assert!(links(original, &[found("b2", "mp4/other-0000000000000000.mp4")]).is_empty());
    }

    /// A transform bucket ingested by an earlier run: its outputs, as the index records them.
    fn transform_bucket(bucket: &str, keys: &[&str]) -> rusqlite::Connection {
        use super::*;
        let db = index_db();
        let dest = MemDest::default();
        let mut objs = BTreeMap::new();
        for (i, k) in keys.iter().enumerate() {
            objs.insert(k.to_string(), format!("transcoded {i}\n").into_bytes());
        }
        let source = MemSource {
            objs,
            page: 7,
            jitter_us: 0,
        };
        let mut j = job("transforms", false, 4);
        j.source = SourceSpec::S3 {
            account: "backblaze:example".into(),
            endpoint: "https://s3.test".into(),
            region: "r".into(),
            bucket: bucket.into(),
            prefix: String::new(),
        };
        go(&j, &source, &dest);
        index_run(&db, &dest, "transforms", false, false);
        db
    }

    /// The D1 lookup finds the stored sightings of an original's candidates, in the configured
    /// buckets only, in at most 100 parameters a statement; its answer links exactly.
    #[test]
    fn ingest_transform_links_lookup_reads_the_index() {
        use pigeon_ingest::transform_links::{
            LinksMany, TransformLinks, TransformSource, reply, statements, valid_option,
            valid_request,
        };
        let db = transform_bucket(
            "example-snap",
            &[
                VERIFIED[0].1,
                VERIFIED[1].1,
                VERIFIED[2].1,
                "mp4/unrelated.mp4",
            ],
        );
        let sources = vec![
            TransformSource {
                account: "backblaze:example".into(),
                bucket: "example-snap".into(),
            },
            TransformSource {
                account: "scaleway:example".into(),
                bucket: "copy".into(),
            },
        ];
        assert!(valid_option(&TransformLinks {
            sources: sources.clone(),
            policy: Default::default(),
        }));
        let mut keys: Vec<String> = VERIFIED.iter().map(|(o, _)| o.to_string()).collect();
        keys.push("x/never-transformed.MOV".into());
        keys.push("x/not-media.zip".into());
        assert!(valid_request(&LinksMany { keys: keys.clone() }));
        let mut rows = Vec::new();
        for s in statements(&sources, &keys) {
            assert!(s.params.len() <= pigeon_ingest::index::MAX_PARAMS);
            rows.extend(super::sql_rows(&db, &s));
        }
        let answer = reply(&sources, &keys, &rows);
        assert_eq!(answer.found.len(), keys.len());
        for (i, (original, output)) in VERIFIED.iter().enumerate() {
            assert_eq!(answer.found[i].len(), 1, "{original}");
            assert_eq!(answer.found[i][0].key, *output);
            assert_eq!(answer.found[i][0].bucket, "example-snap");
            assert_eq!(answer.found[i][0].sha256.len(), 64);
            let l = links(original, &answer.found[i]);
            assert_eq!(l[0].strength, Strength::Exact);
        }
        assert!(answer.found[3].is_empty());
        assert!(answer.found[4].is_empty());
        // Another account's sightings of the same bucket and key are not asked about.
        let other = vec![TransformSource {
            account: "backblaze:other".into(),
            bucket: "example-snap".into(),
        }];
        let rows: Vec<_> = statements(&other, &keys)
            .iter()
            .flat_map(|s| super::sql_rows(&db, s))
            .collect();
        assert!(rows.is_empty());
        assert!(!valid_request(&LinksMany { keys: vec![] }));
        assert!(!valid_request(&LinksMany {
            keys: vec!["a".into(), "a".into()]
        }));
        assert!(!valid_option(&TransformLinks {
            sources: vec![],
            policy: Default::default(),
        }));
    }
    /// R2 in memory beside the D1 index holding a transform bucket, answering `transform-links` as
    /// the Data Worker does (`broken`: as an older Data Worker, with an error).
    struct Linked {
        dest: super::MemDest,
        db: std::sync::Mutex<rusqlite::Connection>,
        sources: Vec<pigeon_ingest::transform_links::TransformSource>,
        broken: bool,
    }

    impl super::Dest for Linked {
        fn head(&self, key: &str) -> Result<Option<super::Head>, super::Error> {
            self.dest.head(key)
        }
        fn head_many(&self, keys: &[String]) -> Result<Vec<Option<super::Head>>, super::Error> {
            self.dest.head_many(keys)
        }
        fn put_blob(
            &self,
            key: &str,
            body: &mut dyn std::io::Read,
            size: u64,
            m: &super::Metrics,
        ) -> Result<(), super::Error> {
            self.dest.put_blob(key, body, size, m)
        }
        fn transform_links(&self, keys: &[String]) -> Result<Vec<Vec<Found>>, super::Error> {
            use pigeon_ingest::transform_links::{
                LinksMany, MANY, reply, statements, valid_request,
            };
            if self.broken {
                return Err(super::Error::Dest(
                    "managed destination refused HTTP 400".into(),
                ));
            }
            assert!(keys.len() <= MANY);
            assert!(valid_request(&LinksMany {
                keys: keys.to_vec()
            }));
            let db = self.db.lock().unwrap();
            let mut rows = Vec::new();
            for s in statements(&self.sources, keys) {
                rows.extend(super::sql_rows(&db, &s));
            }
            Ok(reply(&self.sources, keys, &rows).found)
        }
        fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), super::Error> {
            self.dest.put_object(key, body, t)
        }
        fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, super::Error> {
            self.dest.get_object(key)
        }
    }

    /// The originals, and a transform bucket holding: IMG_0869's output (exact); Photo.JPG's under
    /// its own name and `-2` (both ambiguous); clip.MOV's under `-2` only (ambiguous). none.MOV has
    /// no output, notes.bin is no transformable kind.
    fn linked_setup(broken: bool) -> (super::MemSource, Linked) {
        use super::*;
        let photo = candidates("Photo.JPG");
        let clip = candidates("clip.MOV");
        let outputs = [
            VERIFIED[0].1.to_string(),
            photo[0].key.clone(),
            photo.iter().find(|c| c.suffix == 2).unwrap().key.clone(),
            clip.iter().find(|c| c.suffix == 2).unwrap().key.clone(),
        ];
        let refs: Vec<&str> = outputs.iter().map(String::as_str).collect();
        let db = transform_bucket("example-snap", &refs);
        let mut objs = BTreeMap::new();
        for (k, body) in [
            ("orig/a/IMG_0869.MOV", "movie bytes"),
            ("orig/b/Photo.JPG", "photo bytes"),
            ("orig/c/clip.MOV", "clip bytes"),
            ("orig/d/none.MOV", "none bytes"),
            ("orig/e/notes.bin", "notes bytes"),
        ] {
            objs.insert(k.to_string(), body.as_bytes().to_vec());
        }
        (
            MemSource {
                objs,
                page: 2,
                jitter_us: 20,
            },
            Linked {
                dest: MemDest::default(),
                db: std::sync::Mutex::new(db),
                sources: vec![pigeon_ingest::transform_links::TransformSource {
                    account: "backblaze:example".into(),
                    bucket: "example-snap".into(),
                }],
                broken,
            },
        )
    }

    fn linked_job(
        run_id: &str,
        threads: u32,
        policy: pigeon_ingest::transform_links::Policy,
    ) -> super::JobSpec {
        let mut j = super::job(run_id, false, threads);
        j.transform_links = Some(pigeon_ingest::transform_links::TransformLinks {
            sources: vec![pigeon_ingest::transform_links::TransformSource {
                account: "backblaze:example".into(),
                bucket: "example-snap".into(),
            }],
            policy,
        });
        j
    }

    fn go_linked(j: &super::JobSpec, source: &dyn super::Source, dest: &Linked) -> super::Report {
        use super::*;
        let mut report = run(&Run {
            job: j,
            source,
            dest,
            spool: &MemSpool,
            clock: &Fixed,
            stop: &AtomicBool::new(false),
            watch: None,
        })
        .unwrap();
        report.timings = None;
        report
    }

    /// `link`: every original is read and copied; its line carries its links, the counters count
    /// exact, ambiguous and none, and the index records each link as a hint. Serial and parallel
    /// engines agree.
    #[test]
    fn ingest_transform_links_link_reads_everything_and_records_links() {
        use pigeon_ingest::transform_links::Policy;
        let mut reports = Vec::new();
        for threads in [1, 64] {
            let (objs, dest) = linked_setup(false);
            let source = super::Tagged {
                inner: &objs,
                etags: Default::default(),
                opened: std::sync::Mutex::new(Vec::new()),
            };
            let report = go_linked(&linked_job("linked", threads, Policy::Link), &source, &dest);
            assert_eq!(source.opened.lock().unwrap().len(), 5, "{threads}");
            let c = &report.counters;
            assert_eq!((c.uploaded, c.skipped), (5, 0));
            assert_eq!(c.transform_exact, 1);
            assert_eq!(c.transform_ambiguous, 2);
            assert_eq!(c.transform_none, 1);
            assert_eq!(c.transform_skipped, 0);
            let lines = dest.dest.lines("linked");
            let line = |k: &str| lines.iter().find(|l| l.origin.key == k).unwrap().clone();
            let movie = line("orig/a/IMG_0869.MOV");
            assert_eq!(movie.transform.len(), 1);
            assert_eq!(movie.transform[0].key, VERIFIED[0].1);
            assert_eq!(movie.transform[0].strength, Strength::Exact);
            assert_eq!(line("orig/b/Photo.JPG").transform.len(), 2);
            assert!(
                line("orig/b/Photo.JPG")
                    .transform
                    .iter()
                    .all(|l| l.strength == Strength::Ambiguous)
            );
            assert!(line("orig/d/none.MOV").transform.is_empty());
            assert!(line("orig/e/notes.bin").transform.is_empty());
            // Indexed: one hint per link, from the original's blob.
            let db = dest.db.lock().unwrap();
            super::index_run(&db, &dest.dest, "linked", false, false);
            assert_eq!(
                super::sql_count(
                    &db,
                    "SELECT COUNT(*) FROM index_hints WHERE kind = 'transform_exact'"
                ),
                1
            );
            assert_eq!(
                super::sql_count(
                    &db,
                    "SELECT COUNT(*) FROM index_hints WHERE kind = 'transform_ambiguous'"
                ),
                3
            );
            assert_eq!(
                super::sql_count(
                    &db,
                    &format!(
                        "SELECT COUNT(*) FROM index_hints WHERE a = '{}' AND b = '{}'",
                        movie.sha256, movie.transform[0].sha256
                    )
                ),
                1
            );
            drop(db);
            reports.push(report);
        }
        assert_eq!(reports[0].counters, reports[1].counters);
    }

    /// `skip_transformed`: an original with an exact link is not read, recorded skipped with flag
    /// `transformed` and counted; ambiguous ones and the rest are read. Its hint is from the sighting.
    #[test]
    fn ingest_transform_links_skip_transformed_leaves_exact_ones_unread() {
        use pigeon_ingest::archive::Flag;
        use pigeon_ingest::transform_links::Policy;
        let mut reports = Vec::new();
        for threads in [1, 64] {
            let (objs, dest) = linked_setup(false);
            let source = super::Tagged {
                inner: &objs,
                etags: Default::default(),
                opened: std::sync::Mutex::new(Vec::new()),
            };
            let report = go_linked(
                &linked_job("skipping", threads, Policy::SkipTransformed),
                &source,
                &dest,
            );
            let opened = source.opened.lock().unwrap().clone();
            assert_eq!(opened.len(), 4, "{threads}");
            assert!(!opened.iter().any(|k| k == "orig/a/IMG_0869.MOV"));
            let c = &report.counters;
            assert_eq!((c.uploaded, c.skipped, c.listed), (4, 1, 5));
            assert_eq!(c.transform_skipped, 1);
            assert_eq!(c.transform_skipped_bytes, "movie bytes".len() as u64);
            assert_eq!(
                (c.transform_exact, c.transform_ambiguous, c.transform_none),
                (1, 2, 1)
            );
            let lines = dest.dest.lines("skipping");
            let movie = lines
                .iter()
                .find(|l| l.origin.key == "orig/a/IMG_0869.MOV")
                .unwrap();
            assert_eq!(movie.verdict, super::Verdict::Skipped);
            assert_eq!(movie.flags, vec![Flag::Transformed]);
            assert!(movie.sha256.is_empty());
            assert_eq!(movie.transform[0].strength, Strength::Exact);
            assert!(
                report
                    .flags
                    .iter()
                    .any(|(f, n)| *f == Flag::Transformed && *n == 1)
            );
            let db = dest.db.lock().unwrap();
            super::index_run(&db, &dest.dest, "skipping", false, false);
            assert_eq!(
                super::sql_count(
                    &db,
                    &format!(
                        "SELECT COUNT(*) FROM index_hints WHERE a = 'sighting:{}' AND kind = 'transform_exact'",
                        movie.id
                    )
                ),
                1
            );
            drop(db);
            reports.push(report);
        }
        assert_eq!(reports[0].counters, reports[1].counters);
    }

    /// A destination without the route (an older Data Worker): nothing is linked or skipped, every
    /// original is read, and lookups stop after three failures in a row.
    #[test]
    fn ingest_transform_links_without_the_route_read_everything() {
        use pigeon_ingest::transform_links::Policy;
        let (objs, dest) = linked_setup(true);
        let source = super::Tagged {
            inner: &objs,
            etags: Default::default(),
            opened: std::sync::Mutex::new(Vec::new()),
        };
        let report = go_linked(
            &linked_job("old", 8, Policy::SkipTransformed),
            &source,
            &dest,
        );
        assert_eq!(source.opened.lock().unwrap().len(), 5);
        let c = &report.counters;
        assert_eq!((c.uploaded, c.skipped), (5, 0));
        assert_eq!(
            (
                c.transform_exact,
                c.transform_ambiguous,
                c.transform_none,
                c.transform_skipped
            ),
            (0, 0, 0, 0)
        );
    }

    /// The plan argument: buckets resolve to the accounts of the instance's live runs; unknown
    /// buckets, bad shapes and policies are refused; absent is none.
    #[test]
    fn ingest_transform_links_plan_argument_resolves_buckets() {
        use pigeon_ingest::transform_links::{Policy, plan_line, resolve};
        use serde_json::json;
        let runs = vec![
            ("example-snap".to_string(), "backblaze:example".to_string()),
            ("example-snap".to_string(), "backblaze:example".to_string()),
            ("copy".to_string(), "scaleway:data-example".to_string()),
            ("other".to_string(), "digitalocean:x".to_string()),
        ];
        let got = resolve(
            Some(&json!({"buckets": ["example-snap", "copy"], "policy": "skip_transformed"})),
            &runs,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.policy, Policy::SkipTransformed);
        assert_eq!(got.sources.len(), 2);
        assert_eq!(got.sources[1].account, "scaleway:data-example");
        assert!(plan_line(&got).contains("example-snap (backblaze:example)"));
        let linked = resolve(Some(&json!({"buckets": ["copy"]})), &runs)
            .unwrap()
            .unwrap();
        assert_eq!(linked.policy, Policy::Link);
        assert!(resolve(None, &runs).unwrap().is_none());
        assert!(resolve(Some(&json!(null)), &runs).unwrap().is_none());
        for bad in [
            json!({"buckets": ["missing"]}),
            json!({"buckets": []}),
            json!({"buckets": ["copy"], "policy": "delete"}),
            json!({"buckets": ["copy"], "extra": 1}),
            json!({"buckets": ["copy", "copy"]}),
            json!(["copy"]),
        ] {
            assert!(resolve(Some(&bad), &runs).is_err(), "{bad}");
        }
        // The job option round-trips, and older jobs have none.
        let mut j = super::job("r", false, 1);
        assert!(
            !serde_json::to_string(&j)
                .unwrap()
                .contains("transform_links")
        );
        j.transform_links = Some(got);
        let back: super::JobSpec =
            serde_json::from_str(&serde_json::to_string(&j).unwrap()).unwrap();
        assert_eq!(back, j);
    }
}

/// A source of a small file, a zip of `members` members named with `name_len` filler bytes
/// (long names make long lines), and a last small file.
fn wide_archive(members: usize, name_len: usize) -> MemSource {
    let filler = "n".repeat(name_len);
    let files: Vec<(String, Vec<u8>)> = (0..members)
        .map(|i| {
            (
                format!("docs/{filler}/{i:05}.txt"),
                format!("member {i}\n").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let mut objs = BTreeMap::new();
    objs.insert("a/first.txt".to_string(), b"first\n".to_vec());
    objs.insert("b/wide.zip".to_string(), zip_of(&refs));
    objs.insert("c/last.txt".to_string(), b"last\n".to_vec());
    MemSource {
        objs,
        page: 100,
        jitter_us: 0,
    }
}

/// Checks every manifest part of `run_id` is numbered in order and within a part's lines and
/// bytes, so within the managed destination's control limit. Answers how many there are.
fn parts_within_limits(dest: &MemDest, run_id: &str) -> usize {
    use pigeon_ingest::managed_destination::MAX_CONTROL;
    use pigeon_ingest::manifest::{PART_BYTES, PART_LINES};
    let keys = dest.part_keys(run_id);
    for (seq, key) in keys.iter().enumerate() {
        assert_eq!(*key, pigeon_ingest::manifest::part_key(run_id, seq as u64));
        let body = dest.get(key).unwrap();
        assert!(body.len() <= PART_BYTES, "{key}: {} bytes", body.len());
        assert!(body.len() as u64 <= MAX_CONTROL);
        let lines = body.iter().filter(|b| **b == b'\n').count();
        assert!((1..=PART_LINES).contains(&lines), "{key}: {lines} lines");
    }
    keys.len()
}

/// The sorted, distinct line ids of a manifest.
fn line_ids(lines: Vec<ManifestLine>) -> Vec<String> {
    let mut ids: Vec<String> = lines.into_iter().map(|l| l.id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// A listed archive with more members than one manifest part takes (the DigitalOcean run that
/// failed with `control object exceeds managed limit`) is written as several parts, each within
/// a part's lines and bytes: split by lines (many short names, both engines) and by bytes (long
/// names). Every line is written once, in order, and the checkpoint passes them all.
#[test]
fn ingest_archive_larger_than_a_part_is_split_across_parts() {
    for (members, name_len, engines) in [(5_400, 8, &[1, 16][..]), (280, 16_000, &[1][..])] {
        let source = wide_archive(members, name_len);
        for &threads in engines {
            let dest = MemDest::default();
            let run_id = format!("wide-{members}-{threads}");
            let report = go(&job(&run_id, false, threads), &source, &dest);
            assert_eq!(report.state, pigeon_ingest::manifest::RunState::Done);
            assert_eq!(report.counters.listed, 3);
            assert_eq!(report.counters.files, 3);
            assert_eq!(report.counters.members, members as u64);
            assert_eq!(report.counters.archives_opened, 1);
            assert_eq!(report.counters.failed, 0);
            let parts = parts_within_limits(&dest, &run_id);
            assert!(parts >= 2, "{run_id}: {parts} parts");
            let lines = dest.lines(&run_id);
            assert_eq!(lines.len(), members + 3);
            assert_eq!(line_ids(lines.clone()).len(), members + 3, "each line once");
            assert_eq!(lines[0].origin.key, "a/first.txt");
            assert_eq!(lines[1].origin.key, "b/wide.zip");
            assert!(lines[1].member.is_none());
            assert_eq!(lines[members + 2].origin.key, "c/last.txt");
            let cp: Checkpoint =
                serde_json::from_slice(&dest.get(&checkpoint_key(&run_id)).unwrap()).unwrap();
            assert_eq!(cp.seq, parts as u64);
            assert_eq!(cp.after_key.as_deref(), Some("c/last.txt"));
            assert_eq!(cp.inside, None);
            assert_eq!(cp.counters, report.counters);
        }
    }
}

/// The managed destination's manifest parts and report: create-only, an identical rewrite
/// accepted and a different one refused. A part key in `lose` is never written: the runner
/// fails there, as one whose host went away would stop.
struct Immutable<'d> {
    dest: &'d MemDest,
    lose: Mutex<Option<String>>,
    refused: AtomicU64,
}

impl Dest for Immutable<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.dest.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        self.dest.put_blob(key, body, size, m)
    }
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        self.dest.head_many(keys)
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        if self.lose.lock().unwrap().as_deref() == Some(key) {
            return Err(Error::Dest("managed destination request failed: io".into()));
        }
        if key.contains("/manifest/") || key.ends_with("/report.json") {
            match self.dest.get(key) {
                Some(old) if old == body => return Ok(()),
                Some(_) => {
                    self.refused.fetch_add(1, Ordering::SeqCst);
                    return Err(Error::Dest(
                        "managed destination refused 409: immutable control object differs".into(),
                    ));
                }
                None => {}
            }
        }
        self.dest.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.dest.get_object(key)
    }
}

/// A run that fails between two parts of one archive leaves a checkpoint naming the next part,
/// with the resume key and counters from before the archive and the archive it stopped inside.
/// Resumed (the same run on its own checkpoint, or a continuation given it), the archive is
/// recorded again whole into new parts, opened though R2 now holds it: no written part is
/// rewritten, the counters are an uninterrupted run's (its members found in R2: duplicates, not
/// uploads), and the manifest holds every line id of an uninterrupted run.
#[test]
fn ingest_resume_inside_a_split_archive_redoes_it_in_new_parts() {
    // 10,500 members: the archive in parts of 5,000, 5,000 and 502 lines (its last members in
    // the third), then the last file in a fourth.
    let members = 10_500;
    let source = wide_archive(members, 8);
    let clean_dest = MemDest::default();
    let clean = go(&job("clean", false, 1), &source, &clean_dest);
    assert_eq!(parts_within_limits(&clean_dest, "clean"), 4);
    let clean_ids = line_ids(clean_dest.lines("clean"));
    for (threads, continuation) in [(1, false), (16, true)] {
        let run_id = format!("lost-{threads}");
        let mem = MemDest::default();
        let dest = Immutable {
            dest: &mem,
            lose: Mutex::new(Some(pigeon_ingest::manifest::part_key(&run_id, 2))),
            refused: AtomicU64::new(0),
        };
        let stop = AtomicBool::new(false);
        let session = |job: &JobSpec| {
            run(&Run {
                job,
                source: &source,
                dest: &dest,
                spool: &MemSpool,
                clock: &Fixed,
                stop: &stop,
                watch: None,
            })
        };
        assert!(
            session(&job(&run_id, false, threads)).is_err(),
            "part 2 is lost"
        );
        assert_eq!(mem.part_keys(&run_id).len(), 2);
        // The checkpoint passes the two parts written, not the archive inside them.
        let cp: Checkpoint =
            serde_json::from_slice(&mem.get(&checkpoint_key(&run_id)).unwrap()).unwrap();
        assert_eq!(cp.seq, 2);
        assert_eq!(cp.after_key.as_deref(), Some("a/first.txt"));
        assert_eq!(cp.inside.as_deref(), Some("b/wide.zip"));
        assert_eq!(cp.counters.listed, 1);
        assert_eq!(cp.counters.files, 1);
        assert_eq!(cp.counters.members, 0);
        assert_eq!(cp.counters.archives_opened, 0);

        *dest.lose.lock().unwrap() = None;
        let next = if continuation {
            let mut j = job(&format!("{run_id}-next"), false, threads);
            j.resume = Some(Resume {
                run: run_id.clone(),
                checkpoint: cp,
            });
            j
        } else {
            job(&run_id, false, threads)
        };
        let resumed = next.run.clone();
        let second = session(&next).unwrap();
        assert_eq!(dest.refused.load(Ordering::SeqCst), 0, "no part rewritten");
        assert_eq!(second.state, pigeon_ingest::manifest::RunState::Done);
        let (a, b) = (&second.counters, &clean.counters);
        assert_eq!(a.listed, b.listed);
        assert_eq!(a.listed_bytes, b.listed_bytes);
        assert_eq!(a.files, b.files);
        assert_eq!(a.members, b.members);
        assert_eq!(a.bytes_read, b.bytes_read);
        assert_eq!(a.archives_opened, b.archives_opened);
        assert_eq!(a.failed, 0);
        assert_eq!(
            a.uploaded + a.duplicates,
            b.uploaded + b.duplicates,
            "each line counted once"
        );
        assert!(
            a.duplicates >= members as u64,
            "the redone members were in R2"
        );
        assert_eq!(stored(&mem, "blobs/"), stored(&clean_dest, "blobs/"));
        let parts = parts_within_limits(&mem, &resumed);
        let cp: Checkpoint =
            serde_json::from_slice(&mem.get(&checkpoint_key(&resumed)).unwrap()).unwrap();
        assert_eq!(cp.seq, parts as u64);
        assert_eq!(cp.after_key.as_deref(), Some("c/last.txt"));
        assert_eq!(cp.inside, None);
        assert_eq!(cp.counters, second.counters);
        if continuation {
            // The continuation's own manifest: the archive whole and the last file.
            let mut ids = line_ids(mem.lines(&resumed));
            ids.extend(line_ids(mem.lines(&run_id)));
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids, clean_ids);
            assert_eq!(mem.lines(&resumed).len(), members + 2);
        } else {
            // The abandoned parts repeat ids the redo wrote: one sighting each.
            assert_eq!(parts, 2 + 4);
            assert_eq!(line_ids(mem.lines(&run_id)), clean_ids);
        }
    }
}

// ---- archives not kept (keep_archives false, docs/plans/ingest.md 13.2) ----

/// A run that does not keep archives loses nothing: every line written or found is in R2 (a live
/// run's), and an archive not kept has members, each of them held (stored, already there, or an
/// archive not kept itself), while its own bytes were not written.
fn assert_nothing_lost(lines: &[ManifestLine], dest: &MemDest, dry: bool) {
    let blob = |sha: &str| dest.get(&blob_key(sha)).is_some();
    let held = [
        Verdict::Upload,
        Verdict::WouldUpload,
        Verdict::Duplicate,
        Verdict::NotKept,
    ];
    for l in lines {
        let chain = l.member.as_ref().map_or(&[][..], |m| m.chain.as_slice());
        match (l.verdict, l.reason) {
            (Verdict::Upload | Verdict::Duplicate, _) if !dry => {
                assert!(blob(&l.sha256), "{} {:?} is in R2", l.norm_name, l.verdict)
            }
            (Verdict::NotKept, Reason::Extracted) => {
                assert_eq!(l.r2_key, None);
                let proof = l
                    .extracted
                    .clone()
                    .unwrap_or_else(|| panic!("{} carries its proof", l.norm_name));
                if !dry && !proof.reopened {
                    assert!(!blob(&l.sha256), "{} was not written", l.norm_name);
                }
                let members: Vec<&ManifestLine> = lines
                    .iter()
                    .filter(|m| {
                        m.origin.key == l.origin.key
                            && m.member.as_ref().is_some_and(|mm| {
                                mm.parent_sha256 == l.sha256
                                    && mm.chain.len() == chain.len() + 1
                                    && mm.chain.starts_with(chain)
                            })
                    })
                    .collect();
                assert!(!members.is_empty(), "{} has members", l.norm_name);
                assert_eq!(proof.members, members.len() as u64, "{}", l.norm_name);
                assert_eq!(
                    proof.member_bytes,
                    members.iter().map(|m| m.size).sum::<u64>(),
                    "{}",
                    l.norm_name
                );
                for m in members {
                    assert!(held.contains(&m.verdict), "{} {:?}", m.norm_name, m.verdict);
                }
            }
            (Verdict::NotKept, reason) => {
                assert_eq!(reason, Reason::SeenInRun);
                assert!(
                    lines
                        .iter()
                        .any(|o| o.sha256 == l.sha256 && o.reason == Reason::Extracted),
                    "{} repeats an archive not kept",
                    l.norm_name
                );
            }
            _ => {}
        }
    }
}

/// With `keep_archives` false an archive opened completely is not written, its members are, and
/// its line says `not_kept`; one with a failed, skipped, encrypted, conflicting or unreadable
/// member, past the depth limit, a bomb or over the entries is written whole. The parallel
/// engine makes the serial engine's every decision, live and dry.
#[test]
fn ingest_drops_archives_opened_completely() {
    use pigeon_ingest::archive::Flag;
    let source = archive_planted(false);
    for dry in [false, true] {
        let serial_dest = archive_dest();
        let mut j = archive_job("drop", dry, 1);
        j.keep_archives = false;
        let serial = go(&j, &source, &serial_dest);
        let lines = serial_dest.lines("drop");
        for threads in [3, 64] {
            let dest = archive_dest();
            j.threads = threads;
            let parallel = go(&j, &source, &dest);
            let case = format!("dry {dry}, threads {threads}");
            assert_eq!(serial, parallel, "{case}");
            assert_eq!(lines, dest.lines("drop"), "{case}");
            assert_eq!(
                serial_dest.get(&checkpoint_key("drop")),
                dest.get(&checkpoint_key("drop")),
                "{case}"
            );
            assert_eq!(
                stored(&serial_dest, "blobs/"),
                stored(&dest, "blobs/"),
                "{case}"
            );
        }
        assert_nothing_lost(&lines, &serial_dest, dry);

        let member = |path: &str| {
            lines
                .iter()
                .find(|l| l.member.as_ref().is_some_and(|m| m.path == path))
                .unwrap_or_else(|| panic!("{path}"))
                .clone()
        };
        let top = |key: &str| {
            lines
                .iter()
                .find(|l| l.origin.key == key && l.member.is_none())
                .unwrap()
                .clone()
        };
        let written = if dry {
            Verdict::WouldUpload
        } else {
            Verdict::Upload
        };
        // Opened completely: not kept, at every depth.
        for l in [member("deep2.zip"), member("inner.zip")] {
            assert_eq!((l.verdict, l.reason), (Verdict::NotKept, Reason::Extracted));
            assert_eq!(l.r2_key, None);
            assert_eq!(l.kind, pigeon_ingest::metrics::Kind::Archive);
            assert!(!l.sha256.is_empty() && !l.blake3.is_empty() && l.size > 0);
        }
        assert_eq!(member("level2.txt").member.unwrap().depth, 3);
        assert_eq!(member("level2.txt").verdict, written);
        // A listed copy of an archive not kept is not opened again.
        let copy = top("f/inner-copy.zip");
        assert_eq!(
            (copy.verdict, copy.reason),
            (Verdict::NotKept, Reason::SeenInRun)
        );
        assert_eq!(copy.r2_key, None);
        // Not opened completely: kept whole.
        assert_eq!(member("deep3.zip").verdict, written);
        assert!(member("deep3.zip").flags.contains(&Flag::DepthLimit));
        assert_eq!(member("bad.zip").verdict, written);
        assert!(member("bad.zip").flags.contains(&Flag::Unreadable));
        assert_eq!(member("enc.zip").verdict, written, "an encrypted member");
        assert_eq!(member("links.zip").verdict, written, "a symlink");
        assert_eq!(
            top("b/backup.zip").verdict,
            written,
            "a conflict or a failure"
        );
        assert_eq!(top("d/bomb.zip").verdict, written);
        assert!(top("d/bomb.zip").flags.contains(&Flag::BombSuspect));
        assert_eq!(top("e/many.zip").verdict, written);
        assert!(top("e/many.zip").flags.contains(&Flag::TooManyEntries));
        // A zip R2 holds is not opened, as before.
        assert_eq!(top("c/known.zip").reason, Reason::InR2);
        if !dry {
            assert_eq!(member("flaky.txt").verdict, Verdict::Failed);
            for key in ["b/backup.zip", "d/bomb.zip", "e/many.zip"] {
                assert!(
                    serial_dest.get(&blob_key(&top(key).sha256)).is_some(),
                    "{key}"
                );
            }
        }
        assert_eq!(
            serial.counters.archives_not_kept, 3,
            "{:?}",
            serial.counters
        );
        assert_eq!(
            serial.counters.archives_not_kept_bytes,
            member("deep2.zip").size + member("inner.zip").size + copy.size
        );
        assert_eq!(serial.counters.archives_opened, 7);
    }
}

/// A chain of zips `levels` deep, each holding a file of its own and the next.
fn nested_chain(levels: usize, tag: &str) -> Vec<u8> {
    let mut inner = zip_with(&[(
        "leaf.txt",
        format!("{tag}: the innermost file\n").as_bytes(),
        true,
    )]);
    for level in (0..levels).rev() {
        let own = format!("{tag}: a file at level {level}\n");
        inner = zip_with(&[
            (&format!("level-{level}.txt"), own.as_bytes(), true),
            (&format!("level-{}.zip", level + 1), &inner, false),
        ]);
    }
    inner
}

/// A zip with two members of the same name: only one can be listed and extracted.
fn same_names_zip() -> Vec<u8> {
    let mut z = zip_with(&[
        ("twin-a.txt", b"the first twin\n", false),
        ("twin-b.txt", b"the second twin\n", false),
    ]);
    let from = b"twin-b.txt";
    while let Some(at) = z.windows(from.len()).position(|w| w == from) {
        z[at..at + from.len()].copy_from_slice(b"twin-a.txt");
    }
    z
}

/// The source the depth and re-run tests read: a chain nested past the default depth, a plain
/// zip, a zip whose member is too large for the job, a zip with twin names, and loose files.
fn deep_source() -> MemSource {
    let mut objs = BTreeMap::new();
    objs.insert("a/deep.zip".to_string(), nested_chain(7, "deep"));
    objs.insert(
        "b/plain.zip".to_string(),
        zip_with(&[
            ("one.txt", b"plain one\n", true),
            ("two.txt", b"plain two\n", true),
        ]),
    );
    objs.insert(
        "c/large-member.zip".to_string(),
        zip_with(&[
            ("small.txt", b"small\n", true),
            ("large.bin", &noise(3, 8192), false),
        ]),
    );
    objs.insert("d/twins.zip".to_string(), same_names_zip());
    for i in 0..6 {
        objs.insert(format!("e/{i}.txt"), format!("loose {i}\n").into_bytes());
    }
    MemSource {
        objs,
        page: 3,
        jitter_us: 50,
    }
}

fn deep_job(run_id: &str, threads: u32, keep: bool) -> JobSpec {
    let mut j = job(run_id, false, threads);
    j.keep_archives = keep;
    j.limits.max_depth = 20;
    j.limits.max_member_bytes = 4096;
    j
}

/// Zips nested 8 deep open completely under a depth limit of 20 and none of them is kept, at
/// any level, while every file in them is; a member too large for the job or twin names keep
/// theirs whole. With `keep_archives` true every zip is kept as before.
#[test]
fn ingest_drops_deeply_nested_archives() {
    use pigeon_ingest::archive::Flag;
    let source = deep_source();
    let serial_dest = MemDest::default();
    let serial = go(&deep_job("deep", 1, false), &source, &serial_dest);
    let lines = serial_dest.lines("deep");
    let dest = MemDest::default();
    assert_eq!(serial, go(&deep_job("deep", 8, false), &source, &dest));
    assert_eq!(lines, dest.lines("deep"));
    assert_eq!(stored(&serial_dest, "blobs/"), stored(&dest, "blobs/"));
    assert_nothing_lost(&lines, &serial_dest, false);

    let in_chain: Vec<&ManifestLine> = lines
        .iter()
        .filter(|l| l.origin.key == "a/deep.zip")
        .collect();
    let zips: Vec<&&ManifestLine> = in_chain
        .iter()
        .filter(|l| l.kind == pigeon_ingest::metrics::Kind::Archive)
        .collect();
    assert_eq!(zips.len(), 8, "the listed zip and seven nested");
    for z in &zips {
        assert_eq!((z.verdict, z.reason), (Verdict::NotKept, Reason::Extracted));
        assert!(serial_dest.get(&blob_key(&z.sha256)).is_none());
    }
    let deepest = in_chain
        .iter()
        .filter_map(|l| l.member.as_ref().map(|m| m.depth))
        .max();
    assert_eq!(deepest, Some(8));
    let files: Vec<&&ManifestLine> = in_chain
        .iter()
        .filter(|l| l.kind != pigeon_ingest::metrics::Kind::Archive)
        .collect();
    assert_eq!(files.len(), 8, "a file per level and the leaf");
    assert!(files.iter().all(|l| l.verdict == Verdict::Upload));

    let top = |key: &str| {
        lines
            .iter()
            .find(|l| l.origin.key == key && l.member.is_none())
            .unwrap()
            .clone()
    };
    assert_eq!(top("b/plain.zip").verdict, Verdict::NotKept);
    let large = top("c/large-member.zip");
    assert_eq!(large.verdict, Verdict::Upload, "a member too large");
    assert!(serial_dest.get(&blob_key(&large.sha256)).is_some());
    assert!(
        lines
            .iter()
            .any(|l| l.flags.contains(&Flag::MemberTooLarge))
    );
    let twins = top("d/twins.zip");
    assert_eq!(
        twins.verdict,
        Verdict::Upload,
        "a member hidden by its twin"
    );
    assert!(twins.flags.contains(&Flag::DuplicateNames));
    assert!(serial_dest.get(&blob_key(&twins.sha256)).is_some());
    assert_eq!(serial.counters.archives_not_kept, 9);
    assert_eq!(serial.counters.failed, 0);

    // Kept: every zip is written, and decided as before (no twin flag).
    let kept_dest = MemDest::default();
    let kept = go(&deep_job("kept", 4, true), &source, &kept_dest);
    let kept_lines = kept_dest.lines("kept");
    assert_eq!(kept.counters.archives_not_kept, 0);
    assert!(kept_lines.iter().all(|l| l.verdict != Verdict::NotKept));
    assert!(
        kept_lines
            .iter()
            .all(|l| !l.flags.contains(&Flag::DuplicateNames))
    );
    for l in kept_lines
        .iter()
        .filter(|l| l.kind == pigeon_ingest::metrics::Kind::Archive)
    {
        assert!(
            kept_dest.get(&blob_key(&l.sha256)).is_some(),
            "{}",
            l.norm_name
        );
    }
    assert_eq!(
        kept.counters.uploaded,
        serial.counters.uploaded + serial.counters.archives_not_kept,
        "each zip not kept is kept"
    );
}

/// A run again over the same source, and a continuation of a stopped run, store nothing twice
/// and lose nothing: the archives not kept are opened again, their members found in R2. The
/// index takes a `not_kept` line as a sighting with no blob, so it is never `unchanged`.
#[test]
fn ingest_runs_again_over_archives_not_kept() {
    let source = deep_source();
    let dest = MemDest::default();
    let first = go(&deep_job("first", 4, false), &source, &dest);
    let puts = dest.blob_puts.load(Ordering::SeqCst);
    let blobs = stored(&dest, "blobs/");
    assert_eq!(puts as usize, blobs.len());

    // Again: nothing written, the same archives not kept.
    let again = go(&deep_job("again", 4, false), &source, &dest);
    assert_eq!(dest.blob_puts.load(Ordering::SeqCst), puts);
    assert_eq!(stored(&dest, "blobs/"), blobs);
    assert_eq!(again.counters.uploaded, 0);
    assert_eq!(
        again.counters.archives_not_kept,
        first.counters.archives_not_kept
    );
    assert_nothing_lost(&dest.lines("again"), &dest, false);

    // The index: a sighting for the container, no blob row.
    let db = index_db();
    index_run(&db, &dest, "first", false, false);
    let deep = dest
        .lines("first")
        .into_iter()
        .find(|l| l.origin.key == "a/deep.zip" && l.member.is_none())
        .unwrap();
    assert_eq!(
        sql_count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM index_blobs WHERE sha256 = '{}'",
                deep.sha256
            )
        ),
        0
    );
    assert_eq!(
        sql_count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM index_sightings WHERE id = '{}' AND decision = 'not_kept'",
                deep.id
            )
        ),
        1
    );

    // A run stopped partway, then continued: the same blobs, each written once.
    let fresh = MemDest::default();
    let partial = MemSource {
        objs: source
            .objs
            .iter()
            .take(2)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        page: 3,
        jitter_us: 0,
    };
    go(&deep_job("part", 4, false), &partial, &fresh);
    let cp: Checkpoint =
        serde_json::from_slice(&fresh.get(&checkpoint_key("part")).unwrap()).unwrap();
    assert_eq!(cp.after_key.as_deref(), Some("b/plain.zip"));
    let mut next = deep_job("rest", 4, false);
    next.resume = Some(Resume {
        run: "part".into(),
        checkpoint: cp,
    });
    let rest = go(&next, &source, &fresh);
    assert_eq!(rest.counters.listed, first.counters.listed);
    assert_eq!(
        rest.counters.archives_not_kept,
        first.counters.archives_not_kept
    );
    assert_eq!(stored(&fresh, "blobs/"), blobs);
    assert_eq!(fresh.blob_puts.load(Ordering::SeqCst), puts);
}

/// The DigitalOcean plan's archive options: containers kept by default, `keep_archives` false
/// allowed, nested ZIPs opened 3 deep by default and up to 20, and a continuation keeps its
/// run's settings unless given.
#[test]
fn ingest_digitalocean_plan_archive_options() {
    use pigeon_capabilities::ingest::digitalocean::{archive_options, archives_line};
    use serde_json::json;
    assert_eq!(archive_options(&json!({}), None).unwrap(), (true, 3));
    assert_eq!(
        archive_options(&json!({"keep_archives": false, "archive_depth": 20}), None).unwrap(),
        (false, 20)
    );
    assert_eq!(
        archive_options(&json!({"archive_depth": 1}), None).unwrap(),
        (true, 1)
    );
    for bad in [
        json!({"archive_depth": 21}),
        json!({"archive_depth": 0}),
        json!({"archive_depth": "deep"}),
        json!({"keep_archives": "no"}),
    ] {
        assert!(archive_options(&bad, None).is_err(), "{bad}");
    }
    let mut prior = job("prior", false, 4);
    prior.keep_archives = false;
    prior.limits.max_depth = 12;
    assert_eq!(
        archive_options(&json!({}), Some(&prior)).unwrap(),
        (false, 12)
    );
    assert_eq!(
        archive_options(
            &json!({"keep_archives": true, "archive_depth": 5}),
            Some(&prior)
        )
        .unwrap(),
        (true, 5)
    );
    assert!(archives_line(false).contains("not kept"));
    assert!(archives_line(true).contains("whole"));
}

#[test]
fn data_browse_projects_original_paths_and_distinct_archive_occurrences() {
    use pigeon_ingest::{browse, datastore, manifest, metrics::Kind};
    use serde_json::json;

    let db = index_db();
    let migration = datastore::MIGRATIONS
        .iter()
        .find(|m| m.id == browse::MIGRATION)
        .unwrap();
    for statement in datastore::migration_statements(migration, "now") {
        sql_run(&db, &statement);
    }

    let (source, dest) = planted(3);
    go(&job("browse", false, 2), &source, &dest);
    let template = dest
        .lines("browse")
        .into_iter()
        .find(|line| line.member.is_none())
        .unwrap();
    let make = |key: &str, chain: &[u64], sha: &str, kind: Kind, size: u64| {
        let mut line = template.clone();
        line.origin.account = "digitalocean:mine".into();
        line.origin.bucket = "originals".into();
        line.origin.key = key.into();
        line.id = manifest::line_id(&line.origin, chain);
        line.member = chain.last().map(|&index| manifest::Member {
            parent_sha256: "same-parent-digest".into(),
            path: if chain.len() == 1 {
                "same.zip"
            } else {
                "inner/file.txt"
            }
            .into(),
            raw_name: "unused".into(),
            index,
            depth: chain.len() as u32,
            chain: chain.to_vec(),
        });
        line.kind = kind;
        line.sha256 = sha.into();
        line.size = size;
        line.mime = if kind == Kind::Archive {
            "application/zip"
        } else {
            "text/plain"
        }
        .into();
        line.verdict = Verdict::Upload;
        line
    };
    let file = make("a//file.txt", &[], "f", Kind::Text, 10);
    let alias = make("a", &[], "f", Kind::Text, 10);
    let archive = make("a//list.zip", &[], "archive", Kind::Archive, 100);
    let nested1 = make("a//list.zip", &[1], "nested", Kind::Archive, 20);
    let nested2 = make("a//list.zip", &[2], "nested", Kind::Archive, 20);
    let child1 = make("a//list.zip", &[1, 0], "f", Kind::Text, 10);
    let child2 = make("a//list.zip", &[2, 0], "g", Kind::Text, 40);
    let unsupported = make(&"a/".repeat(34), &[], "g", Kind::Text, 40);

    let parts = [
        browse::apply_part("earliest", &[child1, child2], false),
        browse::apply_part(
            "later",
            &[file, alias, archive, nested1, nested2, unsupported],
            false,
        ),
        browse::apply_part(
            "dry",
            &[make("never.txt", &[], "other", Kind::Text, 1)],
            true,
        ),
    ];
    for _ in 0..2 {
        for statements in &parts {
            for statement in statements {
                sql_run(&db, statement);
            }
        }
    }
    let summary = sql_rows(&db, &browse::summary_query(browse::ROOT))
        .pop()
        .unwrap();
    assert_eq!(
        summary,
        json!({"logical_files":7,"logical_bytes":210,
        "unique_payloads":4,"unique_bytes":170,"child_count":1})
    );
    assert_eq!(
        sql_rows(&db, &browse::coverage_query()),
        vec![json!({"parts":3,"omitted":1})]
    );
    let bucket = browse::bucket_id("digitalocean:mine", "originals");
    let root_nodes = sql_rows(&db, &browse::tree_query(&bucket, None, 5));
    assert_eq!(
        root_nodes.iter().map(|r| &r["name"]).collect::<Vec<_>>(),
        vec!["a", "a"]
    );
    let page = &root_nodes[0];
    let next = (page["name"].as_str().unwrap(), page["id"].as_str().unwrap());
    assert_eq!(
        sql_rows(&db, &browse::tree_query(&bucket, Some(next), 1)),
        root_nodes[1..]
    );
    let folder = root_nodes.iter().find(|r| r["kind"] == "folder").unwrap();
    assert_eq!(folder["key"], "a/");
    let top = sql_rows(
        &db,
        &browse::account_top_query("digitalocean:mine", "folder", 2),
    );
    assert_eq!(top.len(), 2);
    assert!(top.iter().any(|row| row["key"] == "a//"));
    let empty = sql_rows(
        &db,
        &browse::tree_query(folder["id"].as_str().unwrap(), None, 5),
    );
    assert_eq!(empty[0]["name"], "");
    let children = sql_rows(
        &db,
        &browse::tree_query(empty[0]["id"].as_str().unwrap(), None, 5),
    );
    assert_eq!(children[0]["key"], "a//file.txt");
    let zip = children.iter().find(|r| r["kind"] == "archive").unwrap();
    assert_eq!(zip["logical_files"], 5);
    assert_eq!(zip["logical_bytes"], 190);
    let zip_id = zip["id"].as_str().unwrap();
    let nested = sql_rows(&db, &browse::tree_query(zip_id, None, 5));
    assert_eq!(nested.len(), 2);
    assert_ne!(nested[0]["id"], nested[1]["id"]);
    for inner in nested {
        assert_eq!(inner["name"], "same.zip");
        assert_eq!(inner["lineage_placeholder"], 0);
        assert_eq!(inner["child_count"], 1);
        let contents = sql_rows(
            &db,
            &browse::tree_query(inner["id"].as_str().unwrap(), None, 5),
        );
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["member_path"], "inner/file.txt");
        let expected = if inner["member_chain"] == "[1]" {
            "[1,0]"
        } else {
            "[2,0]"
        };
        assert_eq!(contents[0]["member_chain"], expected);
    }
    let mime = sql_rows(&db, &browse::facets_query(zip_id, "mime", 5));
    assert_eq!(
        mime[0],
        json!({"name":"application/zip","files":3,"bytes":140})
    );
    let largest = sql_rows(&db, &browse::largest_query(zip_id, 2));
    assert_eq!(largest[0]["size"], 100);
    assert_eq!(largest[1]["size"], 40);
    assert_eq!(
        sql_rows(&db, &browse::global_top_query("bucket", 1))[0]["id"],
        bucket
    );

    let mut omitted_archive = make("late.zip", &[], "omitted-archive", Kind::Archive, 100);
    omitted_archive.verdict = Verdict::NotKept;
    let (slice, omitted) = browse::project_lines(
        &[omitted_archive, make("late.zip", &[0], "f", Kind::Text, 10)],
        false,
    );
    for statement in &slice {
        sql_run(&db, statement);
    }
    assert_eq!(sql_rows(&db, &browse::coverage_query())[0]["parts"], 3);
    sql_run(&db, &browse::mark_part("historical", omitted));
    let late = sql_rows(&db, &browse::tree_query(&bucket, None, 10))
        .into_iter()
        .find(|row| row["name"] == "late.zip")
        .unwrap();
    assert_eq!(late["lineage_placeholder"], 0);
    assert_eq!(late["sha256"], serde_json::Value::Null);
    assert_eq!(late["logical_files"], 1);
    assert_eq!(late["logical_bytes"], 10);
    assert_eq!(sql_rows(&db, &browse::coverage_query())[0]["parts"], 4);

    let mut query = browse::tree_query(&bucket, Some(next), 2);
    query.sql = format!("EXPLAIN QUERY PLAN {}", query.sql);
    assert!(
        sql_rows(&db, &query)
            .iter()
            .any(|row| { row["detail"].as_str().unwrap().contains("browse_children") })
    );
}

#[test]
fn data_browse_run_history_keeps_outcomes_and_archive_disposition_separate_from_blobs() {
    use pigeon_ingest::{archive::Flag, browse_run as history};
    use serde_json::json;

    let (source, dest) = planted(1);
    go(&job("live", false, 1), &source, &dest);
    let mut line = dest.lines("live")[0].clone();
    line.error = Some("private diagnostic path not for inspection response".into());
    let mut rows = Vec::new();
    for (verdict, reason, flags, expected) in [
        (Verdict::Upload, Reason::New, vec![], "stored"),
        (Verdict::Duplicate, Reason::InR2, vec![], "duplicate"),
        (Verdict::Unchanged, Reason::SameSource, vec![], "unchanged"),
        (Verdict::Failed, Reason::Error, vec![], "failed"),
        (
            Verdict::Skipped,
            Reason::Flagged,
            vec![Flag::BombSuspect, Flag::DepthLimit, Flag::TooManyEntries],
            "skipped",
        ),
        (Verdict::NotKept, Reason::Extracted, vec![], "not_kept"),
    ] {
        line.verdict = verdict;
        line.reason = reason;
        line.flags = flags;
        let cursor = history::Cursor {
            part: 3,
            line: rows.len(),
        };
        let row = history::entry(cursor, &line, false);
        assert_eq!(row["verdict"], expected);
        assert!(row.get("error").is_none());
        if expected == "skipped" {
            let query: history::Query = serde_json::from_value(
                json!({"run":"live","reason":"bomb_suspect","verdict":"skipped"}),
            )
            .unwrap();
            assert!(query.valid());
            assert!(query.matches(&row));
        }
        if expected == "not_kept" {
            assert_eq!(row["archive_disposition"], "extracted_not_kept");
        }
        rows.push(serde_json::to_string(&line).unwrap());
    }
    line.verdict = Verdict::Upload;
    assert_eq!(
        history::entry(history::Cursor::default(), &line, true)["verdict"],
        "would_upload"
    );
    assert_eq!(
        history::part_of("ingest/runs/live/manifest/00000003.jsonl"),
        Some(("live", 3))
    );
    assert!(history::part_of("ingest/runs/../manifest/00000003.jsonl").is_none());

    let db = index_db();
    db.execute_batch(pigeon_ingest::browse::SCHEMA).unwrap();
    db.execute_batch(history::SCHEMA).unwrap();
    let first = rows.join("\n") + "\n{malformed}\n";
    for statement in history::indexed_part("live", 3, &first, false) {
        sql_run(&db, &statement);
    }
    let attempted_replacement = first + &serde_json::to_string(&line).unwrap();
    for statement in history::indexed_part("live", 3, &attempted_replacement, false) {
        sql_run(&db, &statement);
    }
    let dry = serde_json::to_string(&line).unwrap();
    for statement in history::indexed_part("dry", 1, &dry, true) {
        sql_run(&db, &statement);
    }
    let expected = vec![json!({"run":"live"})];
    assert_eq!(
        sql_rows(&db, &history::file_runs(&line.sha256, true, "", 2)),
        expected
    );
    assert_eq!(
        sql_rows(&db, &history::file_runs(&line.id, false, "", 2)),
        expected
    );
    assert_eq!(
        sql_count(&db, "SELECT COUNT(*) FROM browse_history_entries"),
        7
    );
    assert_eq!(
        sql_count(
            &db,
            "SELECT invalid FROM browse_history_parts WHERE run='live' AND part=3",
        ),
        1
    );
    assert_eq!(sql_count(&db, "SELECT COUNT(*) FROM index_blobs"), 0);
}

#[test]
fn data_browse_compact_history_joins_paths_and_lists_file_runs() {
    use pigeon_ingest::{browse, browse_run as history, manifest};
    use serde_json::{Value, json};

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(browse::SCHEMA).unwrap();
    db.execute_batch(history::SCHEMA).unwrap();

    let plain = archive_case_line(
        "a//plain.txt",
        &[],
        None,
        &hash_of(0x11),
        Verdict::Upload,
        Reason::New,
        false,
        None,
    );
    let mut member = archive_case_line(
        "a//archive.zip",
        &[2, 7],
        Some(&hash_of(0x22)),
        &plain.sha256,
        Verdict::Duplicate,
        Reason::InR2,
        false,
        None,
    );
    member.member.as_mut().unwrap().path = "inner/é\".txt".into();
    let lines = [plain, member];
    let text = lines
        .iter()
        .map(|line| serde_json::to_string(line).unwrap() + "\n")
        .collect::<String>();
    for run in ["a-live", "b-live", "c-dry"] {
        let dry = run == "c-dry";
        let part = manifest::part_key(run, 3);
        for statement in browse::apply_part(&part, &lines, dry)
            .into_iter()
            .chain(history::indexed_part(run, 3, &text, dry))
        {
            sql_run(&db, &statement);
        }
    }

    // Fetch one row at a time so the SQL must honor both the cursor and the limit.
    for (line, manifest_line) in lines.iter().enumerate() {
        let cursor = history::Cursor { part: 3, line };
        let rows = sql_rows(&db, &history::page("a-live", cursor, 1));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["line"], line);
        let joined: Value = serde_json::from_str(rows[0]["entry"].as_str().unwrap()).unwrap();
        assert_eq!(joined, history::entry(cursor, manifest_line, false));
    }
    assert!(
        sql_rows(
            &db,
            &history::page("a-live", history::Cursor { part: 3, line: 2 }, 1),
        )
        .is_empty()
    );

    // Both sightings share a hash. The run listing must deduplicate and omit dry runs.
    for (id, by_hash) in [
        (lines[0].sha256.as_str(), true),
        (lines[0].id.as_str(), false),
        (lines[1].id.as_str(), false),
    ] {
        assert_eq!(
            sql_rows(&db, &history::file_runs(id, by_hash, "", 5)),
            [json!({"run":"a-live"}), json!({"run":"b-live"})]
        );
        assert_eq!(
            sql_rows(&db, &history::file_runs(id, by_hash, "a-live", 1)),
            [json!({"run":"b-live"})]
        );
    }
}

#[test]
fn data_browse_compact_history_falls_back_to_exact_manifest_byte_ranges() {
    use pigeon_ingest::{browse, browse_run as history, manifest};

    let db = index_db();
    db.execute_batch(browse::SCHEMA).unwrap();
    db.execute_batch(history::SCHEMA).unwrap();
    let mut original = archive_case_line(
        "archive.zip",
        &[4],
        Some(&hash_of(0x23)),
        &hash_of(0x24),
        Verdict::Upload,
        Reason::New,
        false,
        None,
    );
    original.member.as_mut().unwrap().path = "old/é.txt".into();
    for statement in browse::apply_part(
        &manifest::part_key("original", 0),
        std::slice::from_ref(&original),
        false,
    ) {
        sql_run(&db, &statement);
    }
    let mut changed = original;
    changed.member.as_mut().unwrap().path = "new/雪.txt".into();
    let mut missing = archive_case_line(
        "missing/雪.txt",
        &[],
        None,
        &hash_of(0x25),
        Verdict::Failed,
        Reason::Error,
        false,
        None,
    );
    let changed = serde_json::to_string(&changed).unwrap();
    let failed = serde_json::to_string(&missing).unwrap();
    missing.verdict = Verdict::Upload;
    missing.reason = Reason::New;
    let dry_upload = serde_json::to_string(&missing).unwrap();

    for (run, dry, eol, first, last) in [
        ("changed", false, "\r\n", &changed, &failed),
        ("dry", true, "\n", &dry_upload, &dry_upload),
    ] {
        // An invalid physical line still occupies bytes and a line number.
        let text = format!("{first}{eol}invalid-é{eol}{last}");
        let part = 1;
        let manifest_lines =
            [first, last].map(|raw| serde_json::from_str::<ManifestLine>(raw).unwrap());
        for statement in
            browse::apply_part(&manifest::part_key(run, part.into()), &manifest_lines, dry)
                .into_iter()
                .chain(history::indexed_part(run, part, &text, dry))
        {
            sql_run(&db, &statement);
        }
        let rows = sql_rows(
            &db,
            &history::page(run, history::Cursor { part, line: 0 }, 10),
        );
        assert_eq!(rows.len(), 2);
        let last_offset = first.len() + 2 * eol.len() + "invalid-é".len();
        for (row, line, offset, raw, expected) in [
            (&rows[0], 0, 0, first, &manifest_lines[0]),
            (&rows[1], 2, last_offset, last, &manifest_lines[1]),
        ] {
            assert_eq!(row["line"], line);
            assert!(row["entry"].is_null());
            assert_eq!(row["manifest_offset"], offset);
            let len = row["manifest_length"].as_u64().unwrap() as usize;
            let slice = &text[offset..offset + len];
            // CR may be left as JSON whitespace; the byte range must not include LF.
            assert_eq!(slice.strip_suffix('\r').unwrap_or(slice), raw);
            let recovered: ManifestLine = serde_json::from_str(slice).unwrap();
            let cursor = history::Cursor { part, line };
            assert_eq!(
                history::entry(cursor, &recovered, dry),
                history::entry(cursor, expected, dry)
            );
        }
    }
}

#[test]
fn data_browse_compact_history_upgrades_the_0009_catalog() {
    use pigeon_ingest::{browse, browse_run as history, datastore};
    use serde_json::json;

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute(datastore::MIGRATIONS_TABLE, []).unwrap();
    let apply = |id| {
        let migration = datastore::CATALOG_MIGRATIONS
            .iter()
            .find(|m| m.id == id)
            .unwrap();
        for statement in datastore::migration_statements(migration, "now") {
            sql_run(&db, &statement);
        }
    };
    assert_eq!(history::LEGACY_MIGRATION, "0009_data_browse_history");
    assert_eq!(history::MIGRATION, "0013_compact_browse_history");
    apply(browse::MIGRATION);
    let legacy = datastore::Migration {
        id: history::LEGACY_MIGRATION,
        sql: history::LEGACY_SCHEMA,
    };
    for statement in datastore::migration_statements(&legacy, "then") {
        sql_run(&db, &statement);
    }
    let line = archive_case_line(
        "old/catalog.txt",
        &[],
        None,
        &hash_of(0x26),
        Verdict::Upload,
        Reason::New,
        false,
        None,
    );
    let entry = history::entry(history::Cursor::default(), &line, false);
    db.execute(
        "INSERT INTO browse_run_entries (run, part, line, verdict, reason, entry)
         VALUES ('old', 0, 0, 'stored', 'new', ?)",
        [entry.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO browse_run_parts VALUES ('old', 0, 1, 0)", [])
        .unwrap();
    assert_eq!(
        sql_count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND tbl_name='browse_run_entries' AND sql LIKE '%json_extract%'"
        ),
        2
    );

    for table in ["browse_run_entries", "browse_run_parts"] {
        let clear = datastore::legacy_clear(table, &[]).unwrap();
        assert!(!sql_rows(&db, &clear.any).is_empty());
        sql_run(&db, &clear.delete);
        assert!(sql_rows(&db, &clear.any).is_empty());
    }
    db.execute(
        "DELETE FROM migrations WHERE id=?",
        [history::LEGACY_MIGRATION],
    )
    .unwrap();
    apply(history::MIGRATION);
    assert_eq!(
        sql_rows(
            &db,
            &pigeon_ingest::index::Statement {
                sql: "SELECT id FROM migrations WHERE id IN (?, ?) ORDER BY id".into(),
                params: vec![json!(history::LEGACY_MIGRATION), json!(history::MIGRATION)],
            },
        ),
        [json!({"id":history::MIGRATION})]
    );
    assert_eq!(
        sql_count(&db, "SELECT COUNT(*) FROM browse_history_parts"),
        0
    );
    assert_eq!(
        sql_count(&db, "SELECT COUNT(*) FROM browse_history_entries"),
        0
    );
    assert_eq!(
        sql_count(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('browse_history_entries') WHERE name IN ('entry','origin','account','bucket','key','path','member_path','origin_account','origin_bucket','origin_key')"
        ),
        0
    );
    assert_eq!(
        sql_count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND tbl_name='browse_history_entries' AND sql LIKE '%json_extract%'"
        ),
        0
    );

    assert_eq!(
        sql_count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('browse_run_entries','browse_run_parts','browse_file_run_hash','browse_file_run_sighting')"
        ),
        0
    );
    // Replay the same part: the old marker must no longer suppress it.
    let text = serde_json::to_string(&line).unwrap();
    for statement in history::indexed_part("old", 0, &text, false) {
        sql_run(&db, &statement);
    }
    assert_eq!(
        sql_count(&db, "SELECT COUNT(*) FROM browse_history_parts"),
        1
    );
    for (id, by_hash) in [(&line.sha256, true), (&line.id, false)] {
        let mut query = history::file_runs(id, by_hash, "", 5);
        assert_eq!(sql_rows(&db, &query), [json!({"run":"old"})]);
        query.sql = format!("EXPLAIN QUERY PLAN {}", query.sql);
        assert!(sql_rows(&db, &query).iter().any(|row| {
            let detail = row["detail"].as_str().unwrap();
            detail.contains("SEARCH") && detail.contains("INDEX")
        }));
    }
}

#[test]
fn data_browse_file_paths_read_independent_databases() {
    use pigeon_ingest::browse;
    use serde_json::json;

    let main = index_db();
    let catalog = rusqlite::Connection::open_in_memory().unwrap();
    catalog.execute_batch(browse::SCHEMA).unwrap();
    for (id, hash) in [("a", "payload"), ("b", "older"), ("d", "payload")] {
        main.execute(
            "INSERT INTO index_sightings
             (id,sha256,account,bucket,key,depth,norm_name,size,decision,reason,flags,run,seen_ms)
             VALUES (?,?,'source','bucket','archive.zip',1,'member.txt',1,'upload','new','[]','run',1)",
            [id, hash],
        )
        .unwrap();
    }
    for id in ["a", "b", "c"] {
        catalog.execute(
            "INSERT INTO browse_nodes
             (id,parent,name,kind,account,bucket,key,member_path,member_chain,synthetic)
             VALUES (?,'container','member.txt','file','source','bucket','archive.zip','member.txt','[2]',0)",
            [id],
        )
        .unwrap();
        catalog
            .execute(
                "INSERT INTO browse_entries (id,sighting_id,sha256,size,mime,kind,band,scopes)
             VALUES (?1,?1,'payload',1,'text/plain','file',0,'[]')",
                [id],
            )
            .unwrap();
    }

    let indexed = sql_rows(&main, &browse::indexed_file_paths("payload", true, 0, 1));
    assert_eq!(indexed[0]["sighting"], "a");
    let next = indexed[0]["position"].as_i64().unwrap();
    assert_eq!(
        sql_rows(&main, &browse::indexed_file_paths("payload", true, next, 1))[0]["sighting"],
        "d"
    );
    assert_eq!(
        sql_rows(&catalog, &browse::indexed_file_lineage(&["a", "d"])),
        [json!({"sighting":"a","member_chain":"[2]","browse_parent":"container"})]
    );

    let projected = sql_rows(
        &catalog,
        &browse::projected_file_paths("payload", true, "a", 2),
    );
    assert_eq!(projected[0]["sighting"], "b");
    assert_eq!(projected[1]["sighting"], "c");
    // A prior hash on the same sighting cannot suppress the catalog's current path,
    // and a catalog-only sighting contributes no identity from main.
    let identities = sql_rows(&main, &browse::projected_file_index_identities(&["b", "c"]));
    assert_eq!(identities, [json!({"id":"b","sha256":"older"})]);
    assert_ne!(identities[0]["sha256"], projected[0]["sha256"]);
}

#[test]
fn data_browse_history_replay_checkpoints_only_full_lines() {
    use pigeon_ingest::browse_run::{REPLAY_LINES, replay_frame};

    let (first, bytes) = replay_frame(b"first\nsecond\npart", false);
    assert_eq!(first, [b"first".as_slice(), b"second".as_slice()]);
    assert_eq!(bytes, 13);
    let (last, bytes) = replay_frame(b"partial now whole", true);
    assert_eq!(last, [b"partial now whole".as_slice()]);
    assert_eq!(bytes, 17);
    let many = b"x\n".repeat(REPLAY_LINES + 1);
    let (limited, bytes) = replay_frame(&many, true);
    assert_eq!(limited.len(), REPLAY_LINES);
    assert_eq!(bytes, REPLAY_LINES * 2);
    assert_eq!(replay_frame(b"open line", false), (Vec::new(), 0));
}

#[test]
fn data_browse_migration_does_not_build_indexes_over_legacy_rows() {
    use pigeon_ingest::{browse, datastore, index};

    let db = index_db();
    let migration = datastore::MIGRATIONS
        .iter()
        .find(|m| m.id == browse::MIGRATION)
        .unwrap();
    for statement in datastore::migration_statements(migration, "2026-11-30") {
        if statement
            .sql
            .starts_with("INSERT OR IGNORE INTO migrations")
        {
            continue;
        }
        sql_run(&db, &statement);
    }
    let indexes = index::Statement {
        sql: "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name IN ('index_sightings','index_hints') AND name LIKE 'browse_%'".into(),
        params: Vec::new(),
    };
    assert!(sql_rows(&db, &indexes).is_empty());
    let page = index::Statement {
        sql: "EXPLAIN QUERY PLAN SELECT id FROM index_sightings WHERE sha256=? AND rowid>? ORDER BY rowid LIMIT ?".into(),
        params: vec!["a".repeat(64).into(), 0.into(), 50.into()],
    };
    let plan = sql_rows(&db, &page);
    assert!(plan.iter().any(|row| {
        row["detail"]
            .as_str()
            .unwrap()
            .contains("index_sightings_sha256")
    }));
    assert!(
        !plan
            .iter()
            .any(|row| row["detail"].as_str().unwrap().contains("TEMP B-TREE"))
    );
}

// ---- deleting archives a run proved redundant (docs/plans/data-delete-archives.md) ----

/// The main index and the catalog use independent SQLite connections. A map stands in for
/// the instance's bucket, and deletes can be made to fail as an interruption.
struct ArchiveStore {
    db: rusqlite::Connection,
    catalog: rusqlite::Connection,
    catalog_down: std::cell::Cell<bool>,
    objs: std::cell::RefCell<HashMap<String, (u64, Option<String>)>>,
    failing_deletes: std::cell::Cell<u32>,
}

impl ArchiveStore {
    fn new() -> Self {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute(pigeon_ingest::datastore::MIGRATIONS_TABLE, [])
            .unwrap();
        for m in pigeon_ingest::datastore::MIGRATIONS {
            if m.id == pigeon_ingest::archive_delete::MIGRATION {
                continue;
            }
            for s in pigeon_ingest::datastore::migration_statements(m, "now") {
                sql_run(&db, &s);
            }
        }
        db.execute_batch(pigeon_ingest::archive_delete::STATE_SCHEMA)
            .unwrap();
        let catalog = rusqlite::Connection::open_in_memory().unwrap();
        catalog
            .execute_batch(pigeon_ingest::archive_delete::EVIDENCE_SCHEMA)
            .unwrap();
        Self {
            db,
            catalog,
            catalog_down: Default::default(),
            objs: Default::default(),
            failing_deletes: Default::default(),
        }
    }

    fn count(&self, sql: &str) -> i64 {
        sql_count(&self.db, sql)
    }

    fn project(
        &self,
        run: &str,
        seq: u64,
        lines: &[ManifestLine],
        mode: pigeon_ingest::archive_delete::Projection,
    ) {
        for s in pigeon_ingest::archive_delete::project_part(run, seq, lines, 0, mode) {
            sql_run(&self.catalog, &s);
        }
    }

    /// Applies the index batch and the catalog projection independently.
    fn index(&self, job: &JobSpec, seq: u64, lines: &[ManifestLine]) {
        let key = pigeon_ingest::manifest::part_key(&job.run, seq);
        let mut statements = pigeon_ingest::index::apply_part(&key, lines, job.dry_run, 5);
        statements.push(pigeon_ingest::archive_delete::fence());
        for s in statements {
            sql_run(&self.db, &s);
        }
        if pigeon_ingest::archive_delete::projects(job) {
            self.project(
                &job.run,
                seq,
                lines,
                pigeon_ingest::archive_delete::Projection::Live,
            );
        }
    }
}

impl pigeon_ingest::archive_delete::Store for ArchiveStore {
    async fn rows(
        &self,
        s: &pigeon_ingest::index::Statement,
    ) -> Result<Vec<serde_json::Value>, String> {
        Ok(sql_rows(&self.db, s))
    }

    async fn catalog_rows(
        &self,
        s: &pigeon_ingest::index::Statement,
    ) -> Result<Vec<serde_json::Value>, String> {
        if self.catalog_down.get() {
            return Err("catalog unavailable".into());
        }
        Ok(sql_rows(&self.catalog, s))
    }
    async fn batch(&self, s: Vec<pigeon_ingest::index::Statement>) -> Result<(), String> {
        self.db.execute_batch("BEGIN").unwrap();
        for st in &s {
            if let Err(e) = self
                .db
                .execute(&st.sql, rusqlite::params_from_iter(sql_params(st)))
            {
                self.db.execute_batch("ROLLBACK").unwrap();
                return Err(e.to_string());
            }
        }
        self.db.execute_batch("COMMIT").unwrap();
        Ok(())
    }
    async fn head(&self, key: &str) -> Result<Option<(u64, Option<String>)>, String> {
        Ok(self.objs.borrow().get(key).cloned())
    }
    async fn delete(&self, key: &str) -> Result<(), String> {
        if self.failing_deletes.get() > 0 {
            self.failing_deletes.set(self.failing_deletes.get() - 1);
            return Err("interrupted".into());
        }
        self.objs.borrow_mut().remove(key);
        Ok(())
    }
}

/// Exercise the real archive claim batch against the maintenance trigger on SQLite.
#[test]
fn archive_maintenance_refuses_active_and_racing_deletions_and_recovers() {
    use crate::core::token_block_on as run;
    use pigeon_ingest::archive_delete::{Store, begin, blob_facts, finish, judge, judge_run};
    use pigeon_ingest::datastore::{
        PacedD1, archive_maintenance_query, d1_exists, with_archive_maintenance,
    };
    use pigeon_ingest::index::Statement;
    use serde_json::Value;

    struct D1<'a> {
        store: &'a ArchiveStore,
        before_install: std::cell::RefCell<Option<Vec<Statement>>>,
    }
    impl PacedD1 for D1<'_> {
        async fn query(&self, statement: &Statement) -> Result<Vec<Value>, String> {
            if statement.sql.starts_with("CREATE TRIGGER") {
                let race = self.before_install.take();
                if let Some(claim) = race {
                    self.store.batch(claim).await?;
                }
            }
            if statement.sql.starts_with("SELECT") {
                Ok(sql_rows(&self.store.db, statement))
            } else {
                self.store.batch(vec![statement.clone()]).await?;
                Ok(Vec::new())
            }
        }

        async fn pause(&self, _: u64) {}
    }

    let (store, facts) = archive_case();
    let sha = hash_of(0xa1);
    let evidence = judge(
        &judge_run(&facts).unwrap(),
        &run(blob_facts(&store, "re", &sha)).unwrap(),
    )
    .unwrap();
    let d1 = D1 {
        store: &store,
        before_install: Default::default(),
    };
    let held = || {
        d1_exists(
            &run(d1.query(&archive_maintenance_query())).unwrap(),
            "held",
        )
        .unwrap()
    };
    let claim = |approval| begin(approval, "re", &evidence, "digest", 100);
    let never = || async { panic!("maintenance ran with an active archive deletion") };

    // A claim wins between the first probe and the trigger installation.
    d1.before_install.replace(Some(claim("race")));
    assert!(
        run(with_archive_maintenance::<_, ()>(&d1, never()))
            .unwrap_err()
            .contains("active archive deletion")
    );
    assert!(!held());
    assert_eq!(
        store.count("SELECT COUNT(*) FROM archive_deletions WHERE state='deleting'"),
        1
    );
    assert!(
        run(with_archive_maintenance::<_, ()>(&d1, never()))
            .unwrap_err()
            .contains("active archive deletion")
    );
    assert!(!held());
    run(store.batch(finish("race", &sha, 101, "digest"))).unwrap();

    let (store, _) = archive_case();
    let d1 = D1 {
        store: &store,
        before_install: Default::default(),
    };
    let held = || {
        d1_exists(
            &run(d1.query(&archive_maintenance_query())).unwrap(),
            "held",
        )
        .unwrap()
    };

    // Cancel an apply part way through, then verify the trigger protects the old claim SQL.
    let mut stopped = std::pin::pin!(with_archive_maintenance(
        &d1,
        std::future::pending::<Result<(), String>>()
    ));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(stopped.as_mut(), &mut context).is_pending());
    assert!(held());
    run(store.batch(claim("blocked"))).unwrap();
    assert_eq!(store.count("SELECT COUNT(*) FROM archive_deletions"), 0);
    assert_eq!(store.count("SELECT COUNT(*) FROM archive_delete_audit"), 0);
    assert_eq!(
        store.count(&format!(
            "SELECT COUNT(*) FROM index_blobs WHERE sha256='{sha}'"
        )),
        1
    );

    // An ordinary error releases the trigger, including one left by an interrupted apply.
    let result = run(with_archive_maintenance(&d1, async {
        Err::<(), _>("batch budget".into())
    }));
    assert_eq!(result.unwrap_err(), "batch budget");
    assert!(!held());
    run(with_archive_maintenance(&d1, async { Ok(()) })).unwrap();
    assert!(!held());
    run(store.batch(claim("after"))).unwrap();
    assert_eq!(
        store.count("SELECT COUNT(*) FROM archive_deletions WHERE state='deleting'"),
        1
    );
    assert_eq!(
        store.count(&format!(
            "SELECT COUNT(*) FROM index_blobs WHERE sha256='{sha}'"
        )),
        0
    );
}

fn hash_of(n: u32) -> String {
    format!("{n:064x}")
}

/// A manifest line of `key` at member `chain` (under `parent`), as the engine writes them.
#[allow(clippy::too_many_arguments)]
fn archive_case_line(
    key: &str,
    chain: &[u64],
    parent: Option<&str>,
    sha: &str,
    verdict: Verdict,
    reason: Reason,
    archive: bool,
    extracted: Option<u64>,
) -> ManifestLine {
    let origin = pigeon_ingest::manifest::Origin {
        account: "digitalocean:legacy".into(),
        bucket: "takeout".into(),
        key: key.into(),
        etag: Some("e".into()),
        listed_size: 1000,
        modified: None,
        mail: None,
    };
    ManifestLine {
        id: pigeon_ingest::manifest::line_id(&origin, chain),
        member: parent.map(|p| pigeon_ingest::manifest::Member {
            parent_sha256: p.into(),
            path: format!("m{}", chain.last().unwrap()),
            raw_name: format!("m{}", chain.last().unwrap()),
            index: *chain.last().unwrap(),
            depth: chain.len() as u32,
            chain: chain.to_vec(),
        }),
        origin,
        sha256: sha.into(),
        blake3: format!("b3-{sha}"),
        size: 1000,
        mime: if archive {
            "application/zip"
        } else {
            "text/plain"
        }
        .into(),
        kind: if archive {
            pigeon_ingest::metrics::Kind::Archive
        } else {
            pigeon_ingest::metrics::Kind::Text
        },
        norm_name: key.into(),
        simhash: None,
        verdict,
        reason,
        flags: Vec::new(),
        hints: Vec::new(),
        r2_key: matches!(verdict, Verdict::Upload | Verdict::Duplicate).then(|| blob_key(sha)),
        error: None,
        at_ms: 10,
        not_opened: None,
        transform: Vec::new(),
        extracted: extracted.map(|n| pigeon_ingest::manifest::Extracted {
            members: n,
            member_bytes: n * 1000,
            reopened: true,
        }),
    }
}

/// An earlier run stored three zips whole (one also at a second path); a run that does not keep
/// archives re-opened them: `z` with every member held (one a nested zip itself extracted), `y`
/// with a failed member, and `w` only at its first path. Answers the store and the run's facts.
fn archive_case() -> (ArchiveStore, pigeon_ingest::archive_delete::RunFacts) {
    use Reason::*;
    use Verdict::*;
    let (z, y, w, nz) = (hash_of(0xa1), hash_of(0xa2), hash_of(0xa3), hash_of(0xc1));
    let (m1, m2, n1, y2, w1) = (
        hash_of(0xb1),
        hash_of(0xb2),
        hash_of(0xc2),
        hash_of(0xb4),
        hash_of(0xb5),
    );
    let line = archive_case_line;
    let store = ArchiveStore::new();
    let old = job("old", false, 1);
    store.index(
        &old,
        0,
        &[
            line("a.zip", &[], None, &z, Upload, New, true, None),
            line("y.zip", &[], None, &y, Upload, New, true, None),
            line("w.zip", &[], None, &w, Upload, New, true, None),
            line(
                "other/w.zip",
                &[],
                None,
                &w,
                Duplicate,
                SeenInRun,
                true,
                None,
            ),
        ],
    );
    let mut re = job("re", false, 1);
    re.keep_archives = false;
    store.index(
        &re,
        0,
        &[
            line("a.zip", &[], None, &z, NotKept, Extracted, true, Some(3)),
            line("a.zip", &[0], Some(&z), &m1, Upload, New, false, None),
            line("a.zip", &[1], Some(&z), &m2, Duplicate, InR2, false, None),
            line(
                "a.zip",
                &[2],
                Some(&z),
                &nz,
                NotKept,
                Extracted,
                true,
                Some(1),
            ),
            line("a.zip", &[2, 0], Some(&nz), &n1, Upload, New, false, None),
        ],
    );
    let mut failed = line("y.zip", &[0], Some(&y), "", Failed, Error, false, None);
    failed.r2_key = None;
    store.index(
        &re,
        1,
        &[
            line("y.zip", &[], None, &y, NotKept, Extracted, true, Some(2)),
            failed,
            line("y.zip", &[1], Some(&y), &y2, Upload, New, false, None),
            line("w.zip", &[], None, &w, NotKept, Extracted, true, Some(1)),
            line("w.zip", &[0], Some(&w), &w1, Upload, New, false, None),
        ],
    );
    for sha in [&z, &y, &w, &m1, &m2, &n1, &y2, &w1] {
        store
            .objs
            .borrow_mut()
            .insert(blob_key(sha), (1000, Some(sha.clone())));
    }
    let status: pigeon_ingest::manifest::Status = serde_json::from_value(serde_json::json!({
        "run": "re", "state": "done", "dry_run": false,
        "counters": pigeon_ingest::manifest::Counters::default(),
        "started_ms": 1, "updated_ms": 2, "read_rate": 0.0, "eta_s": null, "last_error": null,
    }))
    .unwrap();
    let report: Report = serde_json::from_value(serde_json::json!({
        "run": "re", "state": "done", "dry_run": false,
        "counters": pigeon_ingest::manifest::Counters::default(), "flags": [],
        "conflicts": [], "failures": [], "not_opened": [], "top_duplicates": [],
        "started_ms": 1, "finished_ms": 2,
    }))
    .unwrap();
    let facts = pigeon_ingest::archive_delete::RunFacts {
        instance: "t".into(),
        run: "re".into(),
        job: Some(re),
        status: Some(status),
        report: Some(report),
        checkpoint: Some(Checkpoint {
            seq: 2,
            ..Checkpoint::default()
        }),
        projected: 0,
        invalid: 0,
    };
    let rows = sql_rows(
        &store.catalog,
        &pigeon_ingest::archive_delete::projected_parts("re", 2),
    );
    let facts = pigeon_ingest::archive_delete::with_projection(facts, &rows);
    (store, facts)
}

fn archive_review(
    store: &ArchiveStore,
    facts: &pigeon_ingest::archive_delete::RunFacts,
    args: pigeon_ingest::archive_delete::Review,
) -> serde_json::Value {
    super::core::token_block_on(pigeon_ingest::archive_delete::review(store, facts, &args)).unwrap()
}

/// A review lists exactly the archive whose every member the run held and that no other
/// sighting keeps, with its evidence; refuses one with a bad member and one kept at another
/// path, each with a reason; and refuses the whole run when it is unfinished, failed, keeps
/// archives, or its evidence is not all projected.
#[test]
fn data_archive_delete_review_lists_only_archives_proven_redundant() {
    use pigeon_ingest::archive_delete::{Review, RunFacts, judge_run};
    use pigeon_ingest::manifest::RunState;
    let (store, facts) = archive_case();
    let (z, y, w) = (hash_of(0xa1), hash_of(0xa2), hash_of(0xa3));
    let all = |cursor: Option<String>, limit: Option<usize>| Review {
        run: "re".into(),
        cursor,
        limit,
        ..Review::default()
    };
    let only = |list: Vec<String>| Review {
        run: "re".into(),
        sha256s: Some(list),
        ..Review::default()
    };
    let answer = archive_review(&store, &facts, all(None, None));
    assert_eq!(answer["run_refused"], serde_json::Value::Null);
    let eligible = answer["eligible"].as_array().unwrap();
    assert_eq!(eligible.len(), 1, "{answer}");
    assert_eq!(eligible[0]["sha256"], z.as_str());
    let evidence = &eligible[0]["evidence"];
    assert_eq!(evidence["members"], 3);
    assert_eq!(evidence["member_bytes"], 3000);
    assert_eq!(evidence["reopened"], true);
    assert_eq!(evidence["parts"], 2);
    assert_eq!(evidence["nested"], serde_json::json!([hash_of(0xc1)]));
    assert_eq!(evidence["sightings"].as_array().unwrap().len(), 1);
    let refused: BTreeMap<String, String> = answer["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["sha256"].as_str().unwrap().to_string(),
                r["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(refused[&y], "member_not_held");
    assert_eq!(refused[&w], "referenced_elsewhere");
    // Paging: one at a time, the cursor carries on, the same evidence comes back.
    let first = archive_review(&store, &facts, all(None, Some(1)));
    assert_eq!(first["next_cursor"], z.as_str());
    assert_eq!(
        first["eligible"][0]["evidence_digest"],
        eligible[0]["evidence_digest"]
    );
    let rest = archive_review(&store, &facts, all(Some(z.clone()), Some(5)));
    assert_eq!(rest["eligible"].as_array().unwrap().len(), 0);
    assert_eq!(rest["refused"].as_array().unwrap().len(), 2);
    assert_eq!(rest["next_cursor"], serde_json::Value::Null);
    // A member blob and an unknown blob are refused, each with its reason.
    let named = archive_review(&store, &facts, only(vec![hash_of(0xb1), hash_of(0xff)]));
    let reasons: Vec<&str> = named["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["not_archive", "not_stored"]);
    // A nested archive's lost member makes its outer archive unproven.
    let (bad_store, bad_facts) = archive_case();
    sql_run(
        &bad_store.catalog,
        &pigeon_ingest::index::Statement {
            sql: "UPDATE archive_delete_members SET class = 0 WHERE parent_sha256 = ?".into(),
            params: vec![serde_json::json!(hash_of(0xc1))],
        },
    );
    let nested = archive_review(&bad_store, &bad_facts, only(vec![z.clone()]));
    assert_eq!(nested["refused"][0]["reason"], "nested_unproven");
    // So does a missing member line.
    sql_run(
        &bad_store.catalog,
        &pigeon_ingest::index::Statement {
            sql: "DELETE FROM archive_delete_members WHERE parent_sha256 = ?".into(),
            params: vec![serde_json::json!(z)],
        },
    );
    let missing = archive_review(&bad_store, &bad_facts, only(vec![z.clone()]));
    assert_eq!(missing["refused"][0]["reason"], "members_missing");

    // The run itself: unfinished, failed, keeping archives, partly projected, a dry run.
    let refusal = |f: &RunFacts| judge_run(f).unwrap_err().reason;
    let mut f = facts.clone();
    f.status.as_mut().unwrap().state = RunState::Running;
    assert_eq!(refusal(&f), "not_finished");
    let unfinished = archive_review(&store, &f, all(None, None));
    assert_eq!(unfinished["run_refused"]["reason"], "not_finished");
    assert_eq!(unfinished["eligible"].as_array().unwrap().len(), 0);
    f.status.as_mut().unwrap().state = RunState::Failed;
    assert_eq!(refusal(&f), "not_succeeded");
    let mut f = facts.clone();
    f.report = None;
    assert_eq!(refusal(&f), "not_finished");
    let mut f = facts.clone();
    f.job.as_mut().unwrap().keep_archives = true;
    assert_eq!(refusal(&f), "keeps_archives");
    let mut f = facts.clone();
    f.job.as_mut().unwrap().dry_run = true;
    assert_eq!(refusal(&f), "dry_run");
    let mut f = facts.clone();
    f.checkpoint.as_mut().unwrap().seq = 3;
    assert_eq!(refusal(&f), "evidence_incomplete");
    let mut f = facts.clone();
    f.instance = "other".into();
    assert_eq!(refusal(&f), "run_not_found");
}

/// Adds a same-bytes pair to the fixture, with an optional extraction at the second location.
fn archive_twin_case(
    twin: ManifestLine,
    extract: bool,
    old_only_location: bool,
) -> (
    ArchiveStore,
    pigeon_ingest::archive_delete::RunFacts,
    Vec<String>,
) {
    use Reason::*;
    use Verdict::*;
    use pigeon_ingest::archive_delete::{projected_parts, with_projection};

    let (store, mut facts) = archive_case();
    let sha = twin.sha256.clone();
    let old = job("old", false, 1);
    let line = archive_case_line;
    let original = line("t/a.zip", &[], None, &sha, Upload, New, true, None);
    assert_eq!(twin.id, original.id);
    let mut old_lines = vec![original];
    if old_only_location {
        old_lines.push(line(
            "c/a.zip",
            &[],
            None,
            &sha,
            Duplicate,
            InR2,
            true,
            None,
        ));
    }
    store.index(&old, 1, &old_lines);
    store
        .objs
        .borrow_mut()
        .insert(blob_key(&sha), (1000, Some(sha.clone())));

    let mut sightings = vec![twin.id.clone()];
    let mut lines = vec![twin];
    if extract {
        let extracted = line(
            "b/a.zip",
            &[],
            None,
            &sha,
            NotKept,
            Extracted,
            true,
            Some(1),
        );
        sightings.push(extracted.id.clone());
        lines.push(extracted);
        lines.push(line(
            "b/a.zip",
            &[0],
            Some(&sha),
            &hash_of(0xd2),
            Upload,
            New,
            false,
            None,
        ));
    }
    sightings.sort();
    let checkpoint = facts.checkpoint.as_mut().unwrap();
    store.index(facts.job.as_ref().unwrap(), checkpoint.seq, &lines);
    checkpoint.seq += 1;
    let rows = sql_rows(&store.catalog, &projected_parts(&facts.run, checkpoint.seq));
    (store, with_projection(facts, &rows), sightings)
}

fn unchanged_archive_twin() -> ManifestLine {
    archive_case_line(
        "t/a.zip",
        &[],
        None,
        &hash_of(0xd1),
        Verdict::Unchanged,
        Reason::SameSource,
        true,
        None,
    )
}

fn review_archive_twin(
    store: &ArchiveStore,
    facts: &pigeon_ingest::archive_delete::RunFacts,
    sha: &str,
) -> serde_json::Value {
    archive_review(
        store,
        facts,
        pigeon_ingest::archive_delete::Review {
            run: facts.run.clone(),
            sha256s: Some(vec![sha.into()]),
            ..Default::default()
        },
    )
}

#[test]
fn data_archive_delete_twin_is_eligible_and_apply_is_idempotent() {
    use super::core::token_block_on as block;
    use pigeon_ingest::archive_delete::{Apply, Item, apply};

    let twin = unchanged_archive_twin();
    let sha = twin.sha256.clone();
    let (store, facts, sightings) = archive_twin_case(twin, true, false);
    let reviewed = review_archive_twin(&store, &facts, &sha);
    let eligible = &reviewed["eligible"][0];
    assert_eq!(eligible["sha256"], sha, "{reviewed}");
    assert_eq!(
        eligible["evidence"]["sightings"],
        serde_json::json!(sightings)
    );
    let plan = Apply {
        approval: "twin-plan".into(),
        run: facts.run.clone(),
        items: vec![Item {
            sha256: sha.clone(),
            size: eligible["size"].as_u64().unwrap(),
            evidence_digest: eligible["evidence_digest"].as_str().unwrap().into(),
        }],
    };
    let applied = block(apply(&store, &facts, &plan, 20)).unwrap();
    assert_eq!(applied["outcomes"][0]["outcome"], "deleted", "{applied}");
    assert!(!store.objs.borrow().contains_key(&blob_key(&sha)));
    assert_eq!(
        store.count(&format!(
            "SELECT COUNT(*) FROM index_blobs WHERE sha256 = '{sha}'"
        )),
        0
    );
    let again = block(apply(&store, &facts, &plan, 21)).unwrap();
    assert_eq!(again["outcomes"][0]["outcome"], "already_deleted");
}

#[test]
fn data_archive_delete_twin_does_not_cover_an_old_only_location() {
    let twin = unchanged_archive_twin();
    let sha = twin.sha256.clone();
    let (store, facts, _) = archive_twin_case(twin, true, true);
    let reviewed = review_archive_twin(&store, &facts, &sha);
    assert_eq!(reviewed["refused"][0]["reason"], "referenced_elsewhere");
    assert!(
        reviewed["refused"][0]["detail"]
            .as_str()
            .unwrap()
            .starts_with("1 other sightings")
    );
}

#[test]
fn data_archive_delete_twin_without_extraction_is_refused() {
    let twin = unchanged_archive_twin();
    let sha = twin.sha256.clone();
    let (store, facts, _) = archive_twin_case(twin, false, false);
    let reviewed = review_archive_twin(&store, &facts, &sha);
    assert_eq!(reviewed["refused"][0]["reason"], "not_extracted_in_run");
}

#[test]
fn data_archive_delete_bad_twin_is_refused() {
    let mut twin = unchanged_archive_twin();
    twin.flags = vec![pigeon_ingest::archive::Flag::BombSuspect];
    let sha = twin.sha256.clone();
    let (store, facts, _) = archive_twin_case(twin, true, false);
    let reviewed = review_archive_twin(&store, &facts, &sha);
    let refused = &reviewed["refused"][0];
    assert_eq!(refused["reason"], "kept_in_run");
    let detail = refused["detail"].as_str().unwrap();
    assert!(detail.contains("verdict unchanged, reason same_source"));
    assert!(!detail.contains("t/a.zip"));
}

/// The owner approves the exact list and evidence digests; the apply re-checks them, refuses a
/// changed digest, deletes the object and its index row and keeps everything else; one stopped
/// by an interrupted delete is fenced from re-indexing, then resumes; running it again changes
/// nothing.
#[test]
fn data_archive_delete_apply_is_bound_resumable_and_idempotent() {
    use super::core::token_block_on as block;
    use pigeon_capabilities::approvals;
    use pigeon_capabilities::data_archive_delete::{digest, summary_lines};
    use pigeon_core::approval::{self, Kind};
    use pigeon_ingest::archive_delete::{
        APPLY_TOOL, Apply, Item, KIND, PLAN_TOOL, Review, apply, approval_payload, payload_items,
    };
    let (store, facts) = archive_case();
    let z = hash_of(0xa1);
    let only_z = || Review {
        run: "re".into(),
        sha256s: Some(vec![z.clone()]),
        ..Review::default()
    };
    let reviewed = archive_review(&store, &facts, only_z());
    let e = &reviewed["eligible"][0];
    let item = Item {
        sha256: z.clone(),
        size: e["size"].as_u64().unwrap(),
        evidence_digest: e["evidence_digest"].as_str().unwrap().into(),
    };

    // The approval binds the instance, run, list and each evidence digest.
    let payload = approval_payload("home-a", "re", std::slice::from_ref(&item));
    let bound = digest("home-a", &payload);
    assert_eq!(
        payload_items(&payload),
        Some(("home-a".into(), "re".into(), vec![item.clone()]))
    );
    let other_digest = Item {
        evidence_digest: hash_of(7),
        ..item.clone()
    };
    let other_blob = Item {
        sha256: hash_of(0xa3),
        ..item.clone()
    };
    for changed in [
        approval_payload("home-a", "re", std::slice::from_ref(&other_digest)),
        approval_payload("home-a", "re", &[item.clone(), other_blob.clone()]),
        approval_payload("home-a", "re2", std::slice::from_ref(&item)),
    ] {
        assert_ne!(digest("home-a", &changed), bound);
    }
    assert_ne!(digest("incumbent-a", &payload), bound);
    // A repeated or unsorted list is no plan.
    assert_eq!(
        payload_items(&approval_payload("w", "re", &[item.clone(), item.clone()])),
        None
    );
    assert_eq!(
        payload_items(&approval_payload(
            "w",
            "re",
            &[other_blob.clone(), item.clone()]
        )),
        None
    );
    let lines = summary_lines(
        "home-a",
        "re",
        std::slice::from_ref(&item),
        std::slice::from_ref(e),
    );
    assert!(lines[0].contains("1 archive blob "), "{lines:?}");
    assert!(lines[2].contains("3 members"), "{lines:?}");
    // Once approved, the platform runs the apply tool on this instance.
    let record = approval::new(
        "ap1".into(),
        Kind::named(KIND),
        "home-a".into(),
        bound.clone(),
        serde_json::json!({ "plan": lines }),
        payload.clone(),
        "svc".into(),
        Some("person-a".into()),
        1,
    );
    let follow = approvals::follow_up(&record).unwrap().unwrap();
    assert_eq!(
        (follow.tool.as_str(), follow.args, follow.scope.as_deref()),
        (
            APPLY_TOOL,
            serde_json::json!({ "plan": "ap1" }),
            Some("home-a")
        )
    );
    assert!(approvals::PLAN_TOOLS.contains(&APPLY_TOOL));
    assert!(!approvals::PLAN_TOOLS.contains(&PLAN_TOOL));

    let indexed = |sha: &str| {
        store.count(&format!(
            "SELECT count(*) FROM index_blobs WHERE sha256 = '{sha}'"
        ))
    };
    let stored = |sha: &str| store.objs.borrow().contains_key(&blob_key(sha));
    let outcome = |answer: &serde_json::Value| {
        answer["outcomes"][0]["outcome"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let plan = |approval: &str, item: &Item| Apply {
        approval: approval.into(),
        run: "re".into(),
        items: vec![item.clone()],
    };

    // A digest other than the evidence's: refused, nothing changes.
    let a = block(apply(&store, &facts, &plan("ap0", &other_digest), 20)).unwrap();
    assert_eq!(outcome(&a), "refused");
    assert_eq!(a["outcomes"][0]["reason"], "evidence_changed");
    assert!(stored(&z) && indexed(&z) == 1);
    // That approval cannot be used again for another list.
    assert_eq!(
        block(apply(&store, &facts, &plan("ap0", &item), 21))
            .unwrap_err()
            .reason,
        "changed"
    );

    // A sighting published after the catalog review still blocks the main D1 fence.
    use pigeon_ingest::archive_delete::{Store, begin, blob_facts, judge, judge_run};
    let evidence = judge(
        &judge_run(&facts).unwrap(),
        &block(blob_facts(&store, "re", &z)).unwrap(),
    )
    .unwrap();
    let late = archive_case_line(
        "new.zip",
        &[],
        None,
        &z,
        Verdict::Duplicate,
        Reason::InR2,
        true,
        None,
    );
    store.index(&job("late", false, 1), 0, std::slice::from_ref(&late));
    block(store.batch(begin("late", "re", &evidence, &item.evidence_digest, 22))).unwrap();
    assert!(stored(&z) && indexed(&z) == 1);
    assert_eq!(
        store.count("SELECT count(*) FROM archive_deletions WHERE approval = 'late'"),
        0
    );
    assert_eq!(
        store.count("SELECT count(*) FROM archive_delete_audit WHERE approval = 'late'"),
        0
    );
    store
        .db
        .execute("DELETE FROM index_sightings WHERE id = ?", [late.id])
        .unwrap();

    // Interrupted at the object's delete: the index row is gone and fenced, the object stays.
    store.failing_deletes.set(1);
    assert!(block(apply(&store, &facts, &plan("ap1", &item), 30)).is_err());
    assert_eq!(indexed(&z), 0);
    assert!(stored(&z));
    assert_eq!(
        store.count("SELECT count(*) FROM archive_deletions WHERE state = 'deleting'"),
        1
    );
    // A part decided before the deletion (the earlier run's, applied again) does not index it.
    let old_line = || {
        archive_case_line(
            "a.zip",
            &[],
            None,
            &z,
            Verdict::Upload,
            Reason::New,
            true,
            None,
        )
    };
    store.index(&job("old", false, 1), 0, &[old_line()]);
    assert_eq!(indexed(&z), 0);
    let during = archive_review(&store, &facts, only_z());
    assert_eq!(during["refused"][0]["reason"], "deletion_in_progress");

    // Resumed without a catalog: the object goes and the tombstone closes.
    store.catalog_down.set(true);
    let a = block(pigeon_ingest::archive_delete::resume(
        &store,
        &facts.instance,
        "test outage".into(),
        &plan("ap1", &item),
        40,
    ))
    .unwrap();
    store.catalog_down.set(false);
    assert_eq!(outcome(&a), "deleted");
    assert_eq!(a["deleted_bytes"], 1000);
    assert!(!stored(&z));
    assert_eq!(indexed(&z), 0);
    assert_eq!(
        store.count(
            "SELECT count(*) FROM archive_deletions WHERE state = 'deleted' AND finished_ms = 40"
        ),
        1
    );
    assert_eq!(
        store.count("SELECT count(*) FROM archive_delete_audit WHERE approval = 'ap1'"),
        2
    );
    // Nothing else went: the members, the other archives, and the sightings (history).
    for sha in [
        hash_of(0xb1),
        hash_of(0xb2),
        hash_of(0xc2),
        hash_of(0xa2),
        hash_of(0xa3),
    ] {
        assert!(stored(&sha) && indexed(&sha) == 1, "{sha}");
    }
    assert_eq!(
        store.count(&format!(
            "SELECT count(*) FROM index_sightings WHERE sha256 = '{z}'"
        )),
        1
    );
    // Again: nothing changes, and it says so.
    let again = block(apply(&store, &facts, &plan("ap1", &item), 50)).unwrap();
    assert_eq!(outcome(&again), "already_deleted");
    assert_eq!(again["deleted_bytes"], 0);
    let after = archive_review(&store, &facts, only_z());
    assert_eq!(after["refused"][0]["reason"], "already_deleted");
    // A later run that stores it again is indexed again: the fence holds only older lines.
    let mut later = old_line();
    later.at_ms = 60;
    store.index(&job("later", false, 1), 0, &[later]);
    assert_eq!(indexed(&z), 1);
}

/// A run that does not keep archives marks each archive it extracted completely with its member
/// count and bytes (the ingest branch's `extracted`), and the projection holds each such archive
/// with them and its members, so the reviewer's counts agree with the marker.
#[test]
fn data_archive_delete_engine_marks_complete_extractions() {
    let source = archive_planted(false);
    let dest = archive_dest();
    let mut j = archive_job("mark", false, 1);
    j.keep_archives = false;
    go(&j, &source, &dest);
    let lines = dest.lines("mark");
    let mut marked = 0;
    for l in &lines {
        if (l.verdict, l.reason) == (Verdict::NotKept, Reason::Extracted) {
            let chain = l.member.as_ref().map_or(&[][..], |m| m.chain.as_slice());
            let members: Vec<&ManifestLine> = lines
                .iter()
                .filter(|m| {
                    m.origin.key == l.origin.key
                        && m.member.as_ref().is_some_and(|mm| {
                            mm.parent_sha256 == l.sha256
                                && mm.chain.len() == chain.len() + 1
                                && mm.chain.starts_with(chain)
                        })
                })
                .collect();
            let marker = l
                .extracted
                .as_ref()
                .expect("an extracted line has its marker");
            assert_eq!(marker.members, members.len() as u64, "{}", l.norm_name);
            assert_eq!(
                marker.member_bytes,
                members.iter().map(|m| m.size).sum::<u64>(),
                "{}",
                l.norm_name
            );
            marked += 1;
        } else {
            assert_eq!(l.extracted, None, "{}", l.norm_name);
        }
    }
    assert!(marked >= 2, "{marked}");
    let store = ArchiveStore::new();
    for (seq, key) in dest.part_keys("mark").iter().enumerate() {
        let text = String::from_utf8(dest.get(key).unwrap()).unwrap();
        let part: Vec<ManifestLine> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        store.index(&j, seq as u64, &part);
    }
    assert_eq!(
        sql_count(
            &store.catalog,
            "SELECT count(*) FROM archive_delete_archives \
             WHERE verdict = 'not_kept' AND reason = 'extracted' AND members > 0"
        ),
        marked
    );
}

/// A parent marker can be in a later part. Rebuild discovers markers first; only members of
/// marked archives (including extracted nested archives) survive the second pass.
#[test]
fn data_archive_delete_rebuild_discovers_late_parents_and_skips_unrelated_members() {
    use pigeon_ingest::archive_delete::{Projection, discovered_parts, projected_parts};
    let store = ArchiveStore::new();
    let (parent, nested, held, unrelated) = (hash_of(1), hash_of(2), hash_of(3), hash_of(4));
    let part0 = [
        archive_case_line(
            "a.zip",
            &[0, 0],
            Some(&nested),
            &held,
            Verdict::Upload,
            Reason::New,
            false,
            None,
        ),
        archive_case_line(
            "a.zip",
            &[0],
            Some(&parent),
            &nested,
            Verdict::NotKept,
            Reason::Extracted,
            true,
            Some(1),
        ),
        archive_case_line(
            "b.zip",
            &[0],
            Some(&unrelated),
            &held,
            Verdict::Upload,
            Reason::New,
            false,
            None,
        ),
    ];
    let part1 = [
        archive_case_line(
            "a.zip",
            &[],
            None,
            &parent,
            Verdict::NotKept,
            Reason::Extracted,
            true,
            Some(1),
        ),
        archive_case_line(
            "b.zip",
            &[],
            None,
            &unrelated,
            Verdict::Upload,
            Reason::New,
            true,
            None,
        ),
    ];
    store.project("re", 0, &part0, Projection::Discover);
    store.project("re", 1, &part1, Projection::Discover);
    assert_eq!(
        sql_rows(&store.catalog, &discovered_parts("re", 2))[0]["discovered"],
        2
    );
    assert_eq!(
        sql_count(
            &store.catalog,
            "SELECT count(*) FROM archive_delete_members"
        ),
        0
    );
    assert_eq!(
        sql_rows(&store.catalog, &projected_parts("re", 2))[0]["parts"],
        0
    );
    store.project("re", 0, &part0, Projection::Members);
    store.project("re", 1, &part1, Projection::Members);
    // Retrying a part is harmless.
    store.project("re", 0, &part0, Projection::Members);
    assert_eq!(
        sql_count(
            &store.catalog,
            "SELECT count(*) FROM archive_delete_members"
        ),
        2
    );
    assert_eq!(
        sql_count(
            &store.catalog,
            &format!(
                "SELECT count(*) FROM archive_delete_members WHERE parent_sha256 = '{unrelated}'"
            )
        ),
        0
    );
    assert_eq!(
        sql_rows(&store.catalog, &projected_parts("re", 2))[0]["parts"],
        2
    );
}

#[test]
fn data_archive_delete_projects_a_dense_part_in_bounded_batches() {
    use pigeon_ingest::archive_delete::{Projection, project_part};
    let store = ArchiveStore::new();
    let parent = hash_of(1);
    let unrelated = hash_of(2);
    let held = hash_of(3);
    let mut lines = Vec::with_capacity(5001);
    lines.push(archive_case_line(
        "a.zip",
        &[],
        None,
        &parent,
        Verdict::NotKept,
        Reason::Extracted,
        true,
        Some(1),
    ));
    lines.push(archive_case_line(
        "a.zip",
        &[0],
        Some(&parent),
        &held,
        Verdict::Upload,
        Reason::New,
        false,
        None,
    ));
    for i in 0..4999 {
        lines.push(archive_case_line(
            "b.zip",
            &[i],
            Some(&unrelated),
            &held,
            Verdict::Upload,
            Reason::New,
            false,
            None,
        ));
    }
    let statements = project_part("re", 0, &lines, 0, Projection::Live);
    assert!(statements.len() < 30, "{}", statements.len());
    for s in &statements {
        assert!(s.params.len() < 100);
        sql_run(&store.catalog, s);
    }
    assert_eq!(
        sql_count(
            &store.catalog,
            "SELECT count(*) FROM archive_delete_members"
        ),
        1
    );
}

/// The legacy catalog cleanup empties a table in bounded batches before it drops it, because one
/// `DROP TABLE` of a multi-GB table times out in D1: a rowid table and a WITHOUT ROWID table with
/// a composite key both clear, a repeat after the drop is a no-op, and anything that is not a
/// legacy catalog table, or a key that is not a plain identifier, is refused.
#[test]
fn legacy_catalog_tables_clear_in_batches_then_drop() {
    use pigeon_ingest::datastore::{LEGACY_CLEAR_BATCH, legacy_clear, primary_key_query};
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE browse_entries (id TEXT, size INTEGER);
         CREATE INDEX browse_entries_size ON browse_entries (size);
         CREATE TABLE archive_delete_members (run TEXT, parent_sha256 TEXT, sighting TEXT,
           PRIMARY KEY (run, parent_sha256, sighting)) WITHOUT ROWID;",
    )
    .unwrap();
    let rows = LEGACY_CLEAR_BATCH * 2 + 17;
    let tx = db.unchecked_transaction().unwrap();
    for n in 0..rows {
        tx.execute(
            "INSERT INTO browse_entries VALUES (?1, ?2)",
            rusqlite::params![format!("e{n}"), n as i64],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO archive_delete_members VALUES ('r', ?1, ?2)",
            rusqlite::params![format!("p{}", n % 7), format!("s{n}")],
        )
        .unwrap();
    }
    tx.commit().unwrap();

    for table in ["browse_entries", "archive_delete_members"] {
        let pk: Vec<String> = sql_rows(&db, &primary_key_query(table))
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_string())
            .collect();
        let clear = legacy_clear(table, &pk).unwrap();
        assert_eq!(sql_rows(&db, &clear.exists).len(), 1);
        let mut batches = 0;
        while !sql_rows(&db, &clear.any).is_empty() {
            sql_run(&db, &clear.delete);
            batches += 1;
            assert!(batches <= 3, "{table} took more than 3 batches");
        }
        assert_eq!(batches, 3, "{table}");
        sql_run(&db, &clear.drop);
        assert!(sql_rows(&db, &clear.exists).is_empty());
        // Repeating after the drop changes nothing.
        sql_run(&db, &clear.drop);
    }
    assert!(legacy_clear("index_blobs", &[]).is_none());
    assert!(legacy_clear("browse_entries", &["id; DROP TABLE index_blobs".into()]).is_none());
}

struct CatalogCleanupD1 {
    db: rusqlite::Connection,
    fail_once: std::cell::Cell<Option<&'static str>>,
}

impl CatalogCleanupD1 {
    fn fixture() -> Self {
        use pigeon_ingest::datastore::LEGACY_CLEAR_BATCH;

        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE archive_deletions (state TEXT);
             CREATE TABLE index_blobs (id INTEGER PRIMARY KEY);
             INSERT INTO index_blobs VALUES (7);
             CREATE TABLE browse_parts (id INTEGER PRIMARY KEY);
             INSERT INTO browse_parts VALUES (11);
             CREATE TABLE browse_entries (id INTEGER);
             CREATE TABLE archive_delete_members (run TEXT, id INTEGER,
               PRIMARY KEY (run, id)) WITHOUT ROWID;",
        )
        .unwrap();
        for sql in [
            "INSERT INTO browse_entries SELECT n FROM rows",
            "INSERT INTO archive_delete_members SELECT 'example-run', n FROM rows",
        ] {
            db.execute(
                &format!(
                    "WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<?1) {sql}"
                ),
                [LEGACY_CLEAR_BATCH + 3],
            )
            .unwrap();
        }
        Self {
            db,
            fail_once: std::cell::Cell::new(None),
        }
    }

    fn count(&self, sql: &str) -> i64 {
        sql_count(&self.db, sql)
    }

    fn trigger_released(&self) {
        assert_eq!(
            self.count("SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'"),
            0
        );
    }

    fn protected_rows_retained(&self) {
        assert_eq!(self.count("SELECT COUNT(*) FROM index_blobs WHERE id=7"), 1);
        assert_eq!(
            self.count("SELECT COUNT(*) FROM browse_parts WHERE id=11"),
            1
        );
    }
}

impl pigeon_ingest::datastore::PacedD1 for CatalogCleanupD1 {
    async fn query(
        &self,
        statement: &pigeon_ingest::index::Statement,
    ) -> Result<Vec<serde_json::Value>, String> {
        if self
            .fail_once
            .get()
            .is_some_and(|prefix| statement.sql.starts_with(prefix))
        {
            self.fail_once.set(None);
            return Err("interrupted".into());
        }
        if statement.sql.starts_with("SELECT") {
            Ok(sql_rows(&self.db, statement))
        } else {
            sql_run(&self.db, statement);
            Ok(Vec::new())
        }
    }

    async fn pause(&self, _: u64) {}
}

#[test]
fn catalog_cleanup_ticks_resume_and_clear_only_approved_tables() {
    use crate::core::token_block_on as run;
    use pigeon_ingest::datastore::{
        CatalogCleanupProgress, CatalogCleanupTick, catalog_cleanup_tick,
    };

    let d1 = CatalogCleanupD1::fixture();
    let tables = ["browse_entries".into(), "archive_delete_members".into()];
    let tick = |tables: &[String], progress: &mut CatalogCleanupProgress| {
        run(catalog_cleanup_tick(&d1, tables, 1, || true, progress))
    };
    let mut progress = CatalogCleanupProgress::default();
    assert_eq!(tick(&tables, &mut progress), Ok(CatalogCleanupTick::More));
    assert_eq!(progress.batches_done, 1);
    assert_eq!(d1.count("SELECT COUNT(*) FROM browse_entries"), 3);
    d1.trigger_released();

    d1.fail_once
        .set(Some("DROP TABLE IF EXISTS browse_entries"));
    let mut progress = CatalogCleanupProgress::default();
    assert!(
        tick(&tables, &mut progress)
            .unwrap_err()
            .contains("interrupted")
    );
    assert_eq!(progress.batches_done, 1);
    assert_eq!(d1.count("SELECT COUNT(*) FROM browse_entries"), 0);
    d1.trigger_released();

    // Replay the original list as if the cursor write were lost.
    let mut progress = CatalogCleanupProgress::default();
    assert_eq!(tick(&tables, &mut progress), Ok(CatalogCleanupTick::More));
    assert_eq!(progress.tables_dropped, 1);
    assert_eq!(d1.count("SELECT COUNT(*) FROM archive_delete_members"), 3);
    d1.trigger_released();
    d1.protected_rows_retained();

    // The final table drop can succeed even if releasing the trigger fails.
    d1.fail_once.set(Some("DROP TRIGGER"));
    let mut progress = CatalogCleanupProgress::default();
    assert!(
        tick(&tables, &mut progress)
            .unwrap_err()
            .contains("Could not release")
    );
    assert_eq!(progress.tables_dropped, 2);
    assert_eq!(
        d1.count(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND
             name IN ('browse_entries', 'archive_delete_members')"
        ),
        0
    );
    assert_eq!(
        d1.count("SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'"),
        1
    );
    let mut release = CatalogCleanupProgress::default();
    assert_eq!(tick(&[], &mut release), Ok(CatalogCleanupTick::Drained));
    assert_eq!(release.batches_done, 0);
    d1.trigger_released();
    d1.protected_rows_retained();

    let mut replay = CatalogCleanupProgress::default();
    assert_eq!(tick(&tables, &mut replay), Ok(CatalogCleanupTick::Drained));
    assert_eq!(replay.batches_done, 0);
    d1.trigger_released();
}

#[test]
fn catalog_cleanup_tick_waits_for_deletion_and_validates_entire_list() {
    use crate::core::token_block_on as run;
    use pigeon_ingest::datastore::{
        CatalogCleanupProgress, CatalogCleanupTick, LEGACY_CLEAR_BATCH, catalog_cleanup_tick,
    };

    let d1 = CatalogCleanupD1::fixture();
    let tick = |tables: &[String], progress: &mut CatalogCleanupProgress| {
        run(catalog_cleanup_tick(&d1, tables, 1, || true, progress))
    };
    let mut progress = CatalogCleanupProgress::default();
    let approved = ["browse_entries".into()];
    // The previous tick was interrupted after installing the trigger and before its second
    // deletion probe. The next tick can release that trigger while leaving the deletion alone.
    d1.db
        .execute_batch(
            "INSERT INTO archive_deletions VALUES ('deleting');
             CREATE TRIGGER archive_deletions_maintenance BEFORE INSERT ON archive_deletions
             WHEN NEW.state = 'deleting' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    assert_eq!(
        tick(&approved, &mut progress),
        Ok(CatalogCleanupTick::PausedForDeletion)
    );
    assert_eq!(progress.batches_done, 0);
    d1.trigger_released();
    d1.db
        .execute("UPDATE archive_deletions SET state='done'", [])
        .unwrap();

    let unapproved = [approved[0].clone(), "index_blobs".into()];
    assert!(tick(&unapproved, &mut progress).is_err());
    assert_eq!(progress.batches_done, 0);
    assert_eq!(
        d1.count("SELECT COUNT(*) FROM browse_entries"),
        (LEGACY_CLEAR_BATCH + 3) as i64
    );
    assert_eq!(tick(&approved, &mut progress), Ok(CatalogCleanupTick::More));
    assert_eq!(progress.batches_done, 1);
    assert_eq!(d1.count("SELECT COUNT(*) FROM browse_entries"), 3);
    assert_eq!(
        d1.count("SELECT COUNT(*) FROM archive_deletions WHERE state='done'"),
        1
    );
    d1.trigger_released();
    d1.protected_rows_retained();
}

/// The cleanup waits and retries only when D1 says the database is busy, never on a statement
/// error.
#[test]
fn legacy_catalog_cleanup_retries_only_a_busy_d1() {
    use pigeon_ingest::datastore::d1_busy;
    assert!(d1_busy(
        "D1_ERROR: D1 DB is overloaded. Too many resources consumed within a 10 second window."
    ));
    assert!(d1_busy(
        "D1_ERROR: D1 DB storage operation exceeded timeout which caused object to be reset."
    ));
    assert!(d1_busy(
        r#"/accounts/a/d1/database/d/query: 429: [{"code":7429,"message":"D1 DB is overloaded. Too many resources consumed within a 10 second window."}]"#
    ));
    assert!(d1_busy(
        r#"query: 429: [{"code":7429,"message":"D1 DB storage operation exceeded timeout which caused object to be reset."}]"#
    ));
    assert!(!d1_busy(
        r#"query: 400: [{"code":7500,"message":"no such table: browse_nodes"}]"#
    ));
}

/// A recorded catalog D1 for the paced 0009 drain: an in-memory SQLite that answers 7429 to the
/// statements in `busy` once each (before running them), and records every statement it ran and
/// every pause it was asked for.
struct BusyD1 {
    db: rusqlite::Connection,
    busy: std::cell::RefCell<Vec<String>>,
    ran: std::cell::RefCell<Vec<String>>,
    pauses: std::cell::RefCell<Vec<u64>>,
}

impl pigeon_ingest::datastore::PacedD1 for BusyD1 {
    fn query(
        &self,
        s: &pigeon_ingest::index::Statement,
    ) -> impl std::future::Future<Output = Result<Vec<serde_json::Value>, String>> {
        let mut busy = self.busy.borrow_mut();
        let answer = if let Some(at) = busy.iter().position(|b| s.sql.starts_with(b.as_str())) {
            busy.remove(at);
            Err(r#"/accounts/a/d1/database/d/query: 429: [{"code":7429,"message":"D1 DB is overloaded. Too many resources consumed within a 10 second window."}]"#.to_string())
        } else if s.sql.starts_with("SELECT") {
            self.ran.borrow_mut().push(s.sql.clone());
            Ok(sql_rows(&self.db, s))
        } else {
            self.ran.borrow_mut().push(s.sql.clone());
            sql_run(&self.db, s);
            Ok(Vec::new())
        };
        std::future::ready(answer)
    }

    fn pause(&self, ms: u64) -> impl std::future::Future<Output = ()> {
        self.pauses.borrow_mut().push(ms);
        std::future::ready(())
    }
}

/// 0013's drain on a catalog D1 that runs out of its 10-second window: a 7429 on a probe, on the
/// index drop and on a delete each waits and tries again instead of failing the apply; the
/// JSON-expression indexes go before the first delete and after 0009's migration row; a budget
/// stop resumes on the next apply; the whole drain, and 0013 after it, repeat as no-ops; a
/// statement error is never retried, and a database that stays busy fails after its retries.
#[test]
fn legacy_history_drain_waits_out_a_busy_d1() {
    use crate::core::token_block_on as run;
    use pigeon_ingest::browse_run as history;
    use pigeon_ingest::datastore::{
        self, LEGACY_CLEAR_BATCH, LEGACY_CLEAR_PAUSE_MS, LEGACY_CLEAR_RETRIES,
        LEGACY_HISTORY_INDEXES, drain_legacy_history,
    };
    let d1 = BusyD1 {
        db: rusqlite::Connection::open_in_memory().unwrap(),
        busy: Default::default(),
        ran: Default::default(),
        pauses: Default::default(),
    };
    let db = &d1.db;
    db.execute(datastore::MIGRATIONS_TABLE, []).unwrap();
    let legacy = datastore::Migration {
        id: history::LEGACY_MIGRATION,
        sql: history::LEGACY_SCHEMA,
    };
    for statement in datastore::migration_statements(&legacy, "then") {
        sql_run(db, &statement);
    }
    let rows = LEGACY_CLEAR_BATCH + 3;
    let tx = db.unchecked_transaction().unwrap();
    for n in 0..rows {
        tx.execute(
            "INSERT INTO browse_run_entries (run, part, line, verdict, reason, entry)
             VALUES ('old', 0, ?1, 'stored', 'new', ?2)",
            rusqlite::params![
                n as i64,
                serde_json::json!({"sha256": format!("h{n}"), "sighting": format!("s{n}"), "dry_run": 0})
                    .to_string()
            ],
        )
        .unwrap();
    }
    tx.execute("INSERT INTO browse_run_parts VALUES ('old', 0, 1, 0)", [])
        .unwrap();
    tx.commit().unwrap();
    let indexes = "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN \
                   ('browse_file_run_hash','browse_file_run_sighting')";
    assert_eq!(sql_count(db, indexes), 2);

    // D1 is busy for a probe, an index drop and a delete, once each.
    *d1.busy.borrow_mut() = vec![
        "SELECT 1 FROM browse_run_entries LIMIT 1".into(),
        "DROP INDEX IF EXISTS browse_file_run_sighting".into(),
        "DELETE FROM browse_run_entries".into(),
    ];
    // A budget of one batch stops part way, asking for another plan.
    let stopped = run(drain_legacy_history(&d1, 1)).unwrap_err();
    assert!(stopped.contains("plan the migration again"), "{stopped}");
    assert_eq!(sql_count(db, "SELECT COUNT(*) FROM browse_run_entries"), 3);
    let ran = d1.ran.borrow().clone();
    assert_eq!(ran[0], "DELETE FROM migrations WHERE id=?");
    let first_delete = ran
        .iter()
        .position(|s| s.starts_with("DELETE FROM browse_run_entries"))
        .unwrap();
    for index in LEGACY_HISTORY_INDEXES {
        let dropped = ran
            .iter()
            .position(|s| s == &format!("DROP INDEX IF EXISTS {index}"))
            .unwrap();
        assert!(0 < dropped && dropped < first_delete, "{ran:?}");
    }
    assert_eq!(sql_count(db, indexes), 0);
    assert_eq!(
        sql_count(
            db,
            "SELECT COUNT(*) FROM migrations WHERE id='0009_data_browse_history'"
        ),
        0
    );
    assert!(d1.busy.borrow().is_empty(), "every busy answer was retried");
    // Three 7429s, each waited out with the first back-off; the one delete paced after.
    let pauses = d1.pauses.borrow().clone();
    assert_eq!(
        pauses.iter().filter(|&&p| p == 2_000).count(),
        3,
        "{pauses:?}"
    );
    assert_eq!(
        pauses
            .iter()
            .filter(|&&p| p == LEGACY_CLEAR_PAUSE_MS)
            .count(),
        1
    );

    // The next apply finishes the drain, busy or not, then 0013 runs.
    d1.busy
        .borrow_mut()
        .push("SELECT 1 FROM browse_run_parts LIMIT 1".into());
    run(drain_legacy_history(&d1, datastore::LEGACY_CLEAR_BATCHES)).unwrap();
    assert_eq!(sql_count(db, "SELECT COUNT(*) FROM browse_run_entries"), 0);
    assert_eq!(sql_count(db, "SELECT COUNT(*) FROM browse_run_parts"), 0);
    // A repeat deletes nothing.
    d1.ran.borrow_mut().clear();
    run(drain_legacy_history(&d1, 0)).unwrap();
    assert!(
        !d1.ran
            .borrow()
            .iter()
            .any(|s| s.starts_with("DELETE FROM browse_run")),
        "{:?}",
        d1.ran.borrow()
    );
    let compact = datastore::CATALOG_MIGRATIONS
        .iter()
        .find(|m| m.id == history::MIGRATION)
        .unwrap();
    for statement in datastore::migration_statements(compact, "now") {
        run(datastore::d1_paced(&d1, &statement, 0)).unwrap();
    }
    assert_eq!(
        sql_count(
            db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN \
             ('browse_run_entries','browse_run_parts','browse_file_run_hash','browse_file_run_sighting')"
        ),
        0
    );
    // After 0013 the drain finds no old tables and runs no index drop or delete.
    d1.ran.borrow_mut().clear();
    run(drain_legacy_history(&d1, 0)).unwrap();
    assert!(
        d1.ran
            .borrow()
            .iter()
            .all(|s| s.starts_with("SELECT") || s.starts_with("DELETE FROM migrations")),
        "{:?}",
        d1.ran.borrow()
    );

    // A statement error is answered at once, without a retry or a pause.
    d1.pauses.borrow_mut().clear();
    let broken = pigeon_ingest::index::Statement {
        sql: "SELECT 1 FROM no_such_table_here".into(),
        params: Vec::new(),
    };
    struct Refusing<'a>(&'a BusyD1, std::cell::Cell<u32>);
    impl pigeon_ingest::datastore::PacedD1 for Refusing<'_> {
        fn query(
            &self,
            s: &pigeon_ingest::index::Statement,
        ) -> impl std::future::Future<Output = Result<Vec<serde_json::Value>, String>> {
            self.1.set(self.1.get() + 1);
            std::future::ready(if s.sql.contains("no_such_table") {
                Err(r#"query: 400: [{"code":7500,"message":"no such table"}]"#.to_string())
            } else {
                Err(r#"query: 429: [{"code":7429,"message":"D1 DB is overloaded."}]"#.to_string())
            })
        }
        fn pause(&self, ms: u64) -> impl std::future::Future<Output = ()> {
            self.0.pause(ms)
        }
    }
    let refusing = Refusing(&d1, Default::default());
    assert!(run(datastore::d1_paced(&refusing, &broken, 0)).is_err());
    assert_eq!(refusing.1.get(), 1);
    assert!(d1.pauses.borrow().is_empty());
    // A database that stays busy fails after its retries, its waits capped at 30 s.
    let probe = pigeon_ingest::index::Statement {
        sql: "SELECT 1".into(),
        params: Vec::new(),
    };
    let error = run(datastore::d1_paced(&refusing, &probe, 0)).unwrap_err();
    assert!(datastore::d1_busy(&error));
    assert_eq!(refusing.1.get(), 1 + 1 + LEGACY_CLEAR_RETRIES);
    assert_eq!(
        *d1.pauses.borrow(),
        [2_000, 4_000, 8_000, 16_000, 30_000, 30_000]
    );
}

/// A refused key check names the provider's HTTP status and S3 error code (and a redirect's
/// region), never the message text, the key or a listing.
#[test]
fn ingest_key_check_names_the_providers_refusal() {
    use pigeon_capabilities::ingest::connections::provider_refusal;
    let body = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>SignatureDoesNotMatch</Code><Message>Signature validation failed for key 006e8e64a0937fe000000001f</Message></Error>"#;
    assert_eq!(
        provider_refusal(403, body),
        "HTTP 403: SignatureDoesNotMatch"
    );
    let moved = "<Error><Code>PermanentRedirect</Code><Region>us-west-004</Region></Error>";
    assert_eq!(
        provider_refusal(301, moved),
        "HTTP 301: PermanentRedirect, region us-west-004"
    );
    assert_eq!(provider_refusal(500, ""), "HTTP 500");
    assert!(!provider_refusal(403, body).contains("006e8e"));
}

// ---- credential probes (docs/plans/console-approvals-home.md, A3) ----

/// A Backblaze key limited to another bucket: `b2_authorize_account` says which, the scope
/// check fails naming it, and the refused read of the approved prefix carries Backblaze's own
/// status, code and message, the bucket and prefix asked for and the key's bucket, where the
/// old write said only "The provider did not allow a read of the approved bucket prefix". The
/// write refuses with the same words; no check ever holds the key.
#[test]
fn ingest_b2_key_probe_names_the_bucket_and_backblaze_code() {
    use pigeon_capabilities::cards::Status;
    use pigeon_capabilities::ingest::probe;
    let endpoint = "https://s3.ca-east-006.backblazeb2.com";
    let (bucket, prefix) = ("example-source-bucket", "exports/");
    let secret = "K006abcdefghijklmnopqrstuvwxyz1";
    let (format, keys) = probe::pair(&format!("0061f2c3a4b5c6d70000000001:{secret}"), 1024);
    assert_eq!(format.status, Status::Ok);
    assert!(keys.is_some());
    let (bad, none) = probe::pair("no-colon-here", 1024);
    assert_eq!(bad.status, Status::Fail);
    assert!(none.is_none());

    let authorized = serde_json::json!({
        "accountId": "1f2c3a4b5c6d",
        "apiInfo": {"storageApi": {
            "s3ApiUrl": endpoint,
            "allowed": {
                "buckets": [{"id": "b1", "name": "example-backup-bucket"}],
                "capabilities": ["listBuckets", "listFiles", "readFiles"],
                "namePrefix": null
            }
        }}
    })
    .to_string();
    let (checks, scope) = probe::b2_authorize(200, &authorized, endpoint, bucket, prefix, false);
    let scope = scope.expect("authorized");
    assert_eq!(scope.bucket.as_deref(), Some("example-backup-bucket"));
    assert_eq!(checks[0].id, "authorize");
    assert_eq!(checks[0].status, Status::Ok);
    assert!(
        checks[0].text.contains("region ca-east-006"),
        "{}",
        checks[0].text
    );
    assert_eq!(checks[1].id, "scope");
    assert_eq!(checks[1].status, Status::Fail);
    assert!(checks[1].text.contains("example-backup-bucket"));
    assert!(
        checks[1]
            .code
            .as_deref()
            .unwrap()
            .contains("key bucket: example-backup-bucket")
    );

    let denied = "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code>\
                  <Message>not entitled</Message></Error>";
    let read = probe::read_prefix(
        "Backblaze",
        403,
        denied,
        bucket,
        prefix,
        scope.bucket.as_deref(),
    );
    assert_eq!(read.id, "read-prefix");
    assert_eq!(read.status, Status::Fail);
    assert!(read.text.contains(bucket) && read.text.contains("example-backup-bucket"));
    let code = read.code.clone().unwrap();
    for want in [
        "403 forbidden",
        "AccessDenied",
        "bucket: example-source-bucket",
        "prefix: exports/",
        "key bucket: example-backup-bucket",
    ] {
        assert!(code.contains(want), "{want} not in {code}");
    }
    // Never the S3 `Message`: it can echo request details such as the key ID
    // (`connections::provider_refusal`'s rule).
    assert!(!code.contains("not entitled"), "{code}");
    // The write refuses with the check's own words and code.
    let refused = probe::refuse(&[format.clone(), read.clone()]).unwrap_err();
    assert!(refused.to_string().contains("AccessDenied"), "{refused}");

    // A key Backblaze does not accept: its status, code and message.
    let (checks, scope) = probe::b2_authorize(
        401,
        r#"{"status":401,"code":"unauthorized","message":"key is not valid"}"#,
        endpoint,
        bucket,
        prefix,
        false,
    );
    assert!(scope.is_none());
    assert_eq!(checks[0].status, Status::Fail);
    assert_eq!(
        checks[0].code.as_deref(),
        Some("401 unauthorized \u{b7} \u{201c}key is not valid\u{201d}")
    );

    // Exactly the approved bucket and prefix, read-only: what a key kept in the owning account
    // must be. Wider is a warning for a key pigeon keeps, a failure for an owned one.
    let exact = |p: serde_json::Value, caps: serde_json::Value| {
        serde_json::json!({"apiInfo": {"storageApi": {"s3ApiUrl": endpoint, "allowed": {
            "buckets": [{"id": "b2", "name": bucket}], "capabilities": caps, "namePrefix": p
        }}}})
        .to_string()
    };
    let (ok, _) = probe::b2_authorize(
        200,
        &exact(
            serde_json::json!(prefix),
            serde_json::json!(["listFiles", "readFiles"]),
        ),
        endpoint,
        bucket,
        prefix,
        true,
    );
    assert_eq!(ok[1].status, Status::Ok, "{:?}", ok[1]);
    let wide = exact(
        serde_json::Value::Null,
        serde_json::json!(["listFiles", "readFiles", "writeFiles"]),
    );
    let (warned, _) = probe::b2_authorize(200, &wide, endpoint, bucket, prefix, false);
    assert_eq!(warned[1].status, Status::Warn, "{:?}", warned[1]);
    let (failed, _) = probe::b2_authorize(200, &wide, endpoint, bucket, prefix, true);
    assert_eq!(failed[1].status, Status::Fail);

    // A listing that worked.
    let listed = "<ListBucketResult><Name>b</Name><Contents><Key>exports/a.zip</Key>\
                  <Size>3</Size></Contents></ListBucketResult>";
    let read = probe::read_prefix("Backblaze", 200, listed, bucket, prefix, None);
    assert_eq!(read.status, Status::Ok, "{read:?}");

    // No value anywhere in what a card keeps.
    let all = serde_json::to_string(&probe::answer(vec![format, read])).unwrap();
    assert!(!all.contains(secret));
}

/// "Use owning account" folded into one card (A5): a shared account tenant's Backblaze key that
/// the record does not keep in the owning account yet is a warning in the probe (the card's
/// record change comes first), and a failure only when the key itself is written.
#[test]
fn ingest_owning_account_is_a_warning_to_probe_and_a_refusal_to_make() {
    use pigeon_capabilities::cards::Status;
    use pigeon_capabilities::ingest::connections::owning_account_check;
    let warned = owning_account_check(true, false);
    assert_eq!(warned.status, Status::Warn);
    assert_eq!(
        warned.text,
        "This key must be kept in the owning account; this card's record change sets that first."
    );
    assert_eq!(owning_account_check(true, true).status, Status::Fail);
    assert_eq!(owning_account_check(false, true).status, Status::Ok);
}

/// A DigitalOcean token is checked against the approved team with `GET /v2/account`: a token
/// of another team, or one DigitalOcean refuses, fails with DigitalOcean's own answer.
#[test]
fn ingest_digitalocean_token_probe_keeps_digitalocean_answer() {
    use pigeon_capabilities::cards::Status;
    use pigeon_capabilities::ingest::probe;
    let team = "5d2e8f1a-0000-4000-8000-00000000abcd";
    let body = |uuid: &str| {
        serde_json::json!({"account": {"status": "active", "droplet_limit": 25, "email": "x@example.com",
            "team": {"uuid": uuid, "name": "tenant-a-data"}}})
        .to_string()
    };
    let ok = probe::digitalocean_account(200, &body(team), team);
    assert_eq!(ok.status, Status::Ok, "{ok:?}");
    assert!(ok.text.contains("tenant-a-data") && ok.text.contains("Droplet limit 25"));
    assert!(
        !serde_json::to_string(&ok)
            .unwrap()
            .contains("x@example.com")
    );
    let other = probe::digitalocean_account(200, &body("someone-else"), team);
    assert_eq!(other.status, Status::Fail);
    assert!(other.code.unwrap().contains("team: someone-else"));
    let refused = probe::digitalocean_account(
        401,
        r#"{"id":"unauthorized","message":"Unable to authenticate you"}"#,
        team,
    );
    assert_eq!(refused.status, Status::Fail);
    assert_eq!(
        refused.code.as_deref(),
        Some("401 unauthorized \u{b7} \u{201c}Unable to authenticate you\u{201d}")
    );
    assert_eq!(
        probe::token("dop_v1_abc", 512, Some("dop_v1_")).status,
        Status::Ok
    );
    assert_eq!(
        probe::token("has space", 512, Some("dop_v1_")).status,
        Status::Fail
    );
    // A secret's format, with no provider to ask.
    use pigeon_capabilities::secrets::secret_format;
    assert_eq!(secret_format("  ").status, Status::Fail);
    assert_eq!(secret_format("two\nlines").status, Status::Fail);
    assert_eq!(secret_format("abc").status, Status::Ok);
}

/// An ingest plan's card checks the connection it reads and whether large-file uploads are
/// ready, from the same answers `data_ingest_connection_verify` and `data_ingest_multipart_check`
/// give: a refused connection fails with the refusal kept; large files only ever warn. Pure.
#[test]
fn ingest_plan_card_checks_connection_and_multipart() {
    use pigeon_capabilities::cards::Status;
    use pigeon_capabilities::ingest::probe::{plan_connection, plan_multipart};
    use serde_json::json;

    let ok = plan_connection("archive", Ok(&json!({"verified": true})));
    assert_eq!((ok.id.as_str(), ok.status), ("connection", Status::Ok));
    let refused = plan_connection(
        "archive",
        Err("Backblaze refused a listing (403 AccessDenied)".into()),
    );
    assert_eq!(refused.status, Status::Fail);
    assert!(refused.text.contains("archive"));
    assert!(refused.code.unwrap().contains("403 AccessDenied"));

    assert!(plan_multipart(Ok(&json!({"available": false}))).is_none());
    let ready = plan_multipart(Ok(&json!({"available": true, "state": "verified"}))).unwrap();
    assert_eq!(ready.status, Status::Ok);
    for answer in [
        json!({"available": true, "state": "saved", "note": "Saved."}),
        json!({"available": true, "state": "failed", "canary": {"passed": false}}),
    ] {
        let c = plan_multipart(Ok(&answer)).unwrap();
        assert_eq!(
            (c.id.as_str(), c.status),
            ("multipart", Status::Warn),
            "{c:?}"
        );
    }
    let unreachable = plan_multipart(Err("The Data Worker has no approved HTTPS origin.".into()));
    assert_eq!(unreachable.unwrap().status, Status::Warn);
}

/// Exact scopes are explicit, bounded and stable across a continuation. No prefix-wide
/// estimate or caller-supplied total can replace the bytes returned by HEAD.
#[test]
fn ingest_digitalocean_exact_key_scope_and_estimate() {
    use pigeon_capabilities::ingest::digitalocean::{MAX_KEYS, key_scope, sample_size};
    use pigeon_core::s3::{Listing, Object};
    use serde_json::json;
    let chosen = json!({"keys":["p/z", "p/a"]});
    let keys = key_scope(&chosen, "p/", None).unwrap();
    assert_eq!(keys, Some(vec!["p/a".into(), "p/z".into()]));
    for field in ["prefix", "continue", "only"] {
        let mut args = chosen.clone();
        args[field] = json!("p/");
        assert!(key_scope(&args, "p/", None).is_err());
    }
    for bad in [
        json!([]),
        json!(null),
        json!([3]),
        json!([""]),
        json!(["elsewhere/z"]),
        json!(["p/z", "p/z"]),
        json!(["p/../z"]),
        json!(vec!["p/k"; MAX_KEYS + 1]),
        json!(
            (0..20)
                .map(|i| format!("p/{i}{}", "z".repeat(980)))
                .collect::<Vec<_>>()
        ),
    ] {
        assert!(key_scope(&json!({"keys":bad}), "p/", None).is_err());
    }
    let mut j = job("prior", false, 1);
    j.keys = keys.clone();
    assert_eq!(
        key_scope(&json!({"continue":"prior"}), "p/", Some(&j)).unwrap(),
        keys
    );
    assert!(key_scope(&json!({"continue":"prior", "prefix":"p/"}), "p/", Some(&j)).is_err());
    assert!(key_scope(&json!({}), "p/narrow/", Some(&j)).is_err());
    let page = Listing {
        objects: vec![Object {
            key: "p/z".into(),
            size: 73,
            etag: "etag".into(),
            last_modified: String::new(),
        }],
        prefixes: vec![],
        next: None,
    };
    let (bytes, objects, extrapolated, summary) = sample_size(&page, &chosen, Some(2)).unwrap();
    assert_eq!((bytes, objects, extrapolated), (73, 1, false));
    assert_eq!(
        summary,
        json!({"keys":2,"objects":1,"bytes":73,"missing_keys":1,"first_page_only":false})
    );
    assert!(sample_size(&page, &json!({"size_bytes":72}), Some(2)).is_err());
}

/// The multipart canary's `start` on an instance whose D1 database is past 4 GiB. D1 answers
/// every statement's metadata with `size_after`, the database's size in bytes; the Workers SDK's
/// `D1ResultMeta` reads it into `usize`, 32 bits on the wasm32 Data Worker, so once the database
/// passed 4 GiB every `D1Result::meta()` failed ("invalid value: integer `8957358080`, expected
/// usize"), even the `INSERT OR IGNORE` that only wanted `changes`, and ingest skipped every
/// object over 16 MiB. The Data Worker now reads D1's metadata as `datastore::D1Meta` only.
///
/// This suite runs natively, where `usize` is 64 bits, so decoding into the SDK's type would
/// pass here and still fail in WASM. The scenario decodes `D1Meta` instead, whose counts are
/// `u64` on every target, and checks that the Data Worker reads D1 metadata no other way.
#[test]
fn d1_metadata_holds_a_database_past_four_gib() {
    use pigeon_ingest::datastore::D1Meta;
    use serde_json::json;
    let size = 8_957_358_080_u64;
    assert!(size > u64::from(u32::MAX));
    // A `run()` as D1 answers it, with the fields D1 adds that the Worker ignores.
    let meta: D1Meta = serde_json::from_value(json!({
        "served_by": "v3-prod",
        "served_by_region": "WEUR",
        "served_by_primary": true,
        "timings": {"sql_duration_ms": 0.21},
        "duration": 0.21,
        "changes": 1,
        "last_row_id": 5_000_000_001_i64,
        "changed_db": true,
        "size_after": size,
        "rows_read": 0,
        "rows_written": 5_000_000_000_u64,
        "total_attempts": 1,
    }))
    .unwrap();
    assert_eq!(
        meta,
        D1Meta {
            changes: Some(1),
            rows_read: Some(0),
            rows_written: Some(5_000_000_000),
            size_after: Some(size),
        }
    );
    // The `SELECT 1` behind `database_sizes` and the catalog watermark: the same type.
    let meta: D1Meta = serde_json::from_value(json!({"size_after": 10_000_000_000_u64})).unwrap();
    assert_eq!(meta.size_after, Some(10_000_000_000));
    assert_eq!(meta.changes, None);
    // A negative or fractional count is no count.
    assert!(serde_json::from_value::<D1Meta>(json!({"size_after": -1})).is_err());
    assert!(serde_json::from_value::<D1Meta>(json!({"changes": 1.5})).is_err());

    // The Data Worker never calls the SDK's `D1Result::meta()`: only `store::meta_of` reads
    // D1's metadata, from the raw result.
    let mut root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while !root.join("src/data-worker/src").exists() {
        assert!(root.pop(), "src/data-worker is above the checkout");
    }
    let mut dirs = vec![root.join("src/data-worker/src")];
    let mut readers = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                let calls = text.matches(".meta()").count();
                if calls > 0 || text.contains("D1ResultMeta") {
                    readers.push((
                        path.file_name().unwrap().to_string_lossy().into_owned(),
                        calls,
                    ));
                }
            }
        }
    }
    assert_eq!(readers, vec![("store.rs".to_string(), 1)]);
}

/// A live exact-key DigitalOcean plan shaped like a real one: 14 keys on a named connection,
/// the default s-4vcpu-8gb Droplet with a 256 GiB volume for 652 minutes, archives not kept and
/// every stored ZIP reopened, inflation limited to 96 GiB a tree and 64 GiB a member, objects
/// over 16 MiB skipped (no multipart publisher yet).
fn delegable_plan() -> serde_json::Value {
    use serde_json::json;
    let keys: Vec<String> = (0..14)
        .rev()
        .map(|n| format!("vault/q3/part-{n:02}.zip"))
        .collect();
    json!({
        "adapter": "digitalocean",
        "job": {
            "run": "0123456789abcdef0123456789abcdef",
            "instance": "home-a",
            "source": {
                "kind": "s3",
                "account": "digitalocean:do-example-import",
                "endpoint": "https://fra1.digitaloceanspaces.com",
                "region": "fra1",
                "bucket": "pvault",
                "prefix": "vault/q3/",
            },
            "dest": {"endpoint": "https://acct.r2.cloudflarestorage.com", "bucket": "home-a-data"},
            "dry_run": false,
            "keep_archives": false,
            "fingerprints": false,
            "limits": serde_json::to_value(Limits {
                max_total_bytes: 96 << 30,
                max_member_bytes: 64 << 30,
                ..Limits::default()
            })
            .unwrap(),
            "threads": 32,
            "commit": "4a1631a16fd34c39c042d99925916d00bcd7fc2f",
            "max_minutes": 652,
            "skip_over": 16_777_216u64,
            "keys": keys,
            "reopen_kept_archives": "all",
        },
        "account": "acct",
        "team": "team",
        "revision": 7,
        "audit_bucket": "home-a-jobs-audit",
        "volume_gib": 256,
        "spool_bytes": 256u64 * (1 << 30) * 4 / 5,
        "max_minutes": 652,
        "bootstrap": "policy",
        "connection": {"name": "do-example-import", "scope": "read", "generation": "g"},
        "source_origin": "https://data.example",
        "destination": {"origin": "https://data.example", "max_bytes": 1, "max_objects": 1},
        "compute": {"pin": {"team": "t", "generation": "g"}, "origin": "https://data.example"},
        "max_live_bytes": 752_000_000_000u64,
    })
}

/// A plan's delegation facts (docs/plans/approval-delegation.md): exactly what a grant matches,
/// read strictly from the approval's payload.
#[test]
fn ingest_digitalocean_delegation_facts() {
    use pigeon_capabilities::ingest::delegation_facts;
    let plan = delegable_plan();
    let facts = delegation_facts(&plan).unwrap();
    let mut keys: Vec<String> = (0..14)
        .map(|n| format!("vault/q3/part-{n:02}.zip"))
        .collect();
    keys.sort();
    assert_eq!(facts.adapter, "digitalocean");
    assert_eq!(facts.instance, "home-a");
    assert_eq!(facts.connection, "do-example-import");
    assert_eq!(facts.keys, Some(keys));
    assert!(!facts.dry_run && !facts.keep_archives);
    assert_eq!(facts.reopen_kept_archives.as_deref(), Some("all"));
    assert_eq!(facts.max_live_bytes, Some(752_000_000_000));
    assert_eq!(facts.max_minutes, Some(652));
    assert!(!facts.continuation && !facts.extras, "{facts:?}");
    assert_eq!(facts.archive_inflated_gib, Some(96));
    assert_eq!(facts.archive_member_gib, Some(64));
    assert_eq!(facts.skip_over, Some(16_777_216));
    assert_eq!(facts.scratch_gib, Some(256));
    // $0.071/hour for 652 minutes, and 256 GiB at $0.10 a GiB-month for as long.
    let expected = 0.071 * 652.0 / 60.0 + 0.1 * 256.0 * 652.0 / 60.0 / 730.0;
    assert!(
        (facts.usd_bound - expected).abs() < 1e-9,
        "{}",
        facts.usd_bound
    );
    assert!((facts.usd_bound - 1.15).abs() < 0.01);

    // Unknown fields are refused, at the top or inside the job.
    for path in [&[][..], &["job"][..], &["destination"][..]] {
        let mut odd = plan.clone();
        let mut at = &mut odd;
        for field in path {
            at = &mut at[*field];
        }
        at["extra"] = serde_json::json!(true);
        assert!(delegation_facts(&odd).is_err(), "{path:?}");
    }
    let mut odd = plan.clone();
    odd["adapter"] = "scaleway".into();
    assert!(delegation_facts(&odd).is_err());

    // A plan made before the live cap was recorded reads as no cap.
    let mut old = plan.clone();
    old.as_object_mut().unwrap().remove("max_live_bytes");
    assert_eq!(delegation_facts(&old).unwrap().max_live_bytes, None);

    // The plan's default inflation limits for its scratch read as None; no skip reads as None.
    let mut plain = plan.clone();
    plain["job"]["limits"] = serde_json::to_value(Limits::default()).unwrap();
    plain["job"].as_object_mut().unwrap().remove("skip_over");
    let facts = delegation_facts(&plain).unwrap();
    assert_eq!(
        (
            facts.archive_inflated_gib,
            facts.archive_member_gib,
            facts.skip_over
        ),
        (None, None, None)
    );
    assert!(!facts.extras);

    // Anything outside the delegable shape sets `extras`.
    let local = {
        let mut local = plan.clone();
        local["scratch"] = "local".into();
        delegation_facts(&local).unwrap()
    };
    assert!(local.extras && local.scratch_gib.is_none());
    let outside = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut changed = plan.clone();
        edit(&mut changed);
        delegation_facts(&changed).unwrap().extras
    };
    assert!(outside(&|p| {
        p["job"].as_object_mut().unwrap().remove("keys");
    }));
    assert!(outside(&|p| p["job"]["revalidate"] = true.into()));
    assert!(outside(&|p| p["job"]["only_over"] = 1.into()));
    assert!(outside(&|p| p["job"]["fingerprints"] = true.into()));
    assert!(outside(&|p| p["job"]["limits"]["max_depth"] = 5.into()));
    assert!(outside(&|p| p["job"]["limits"]["max_entries"] = 7.into()));
    assert!(outside(&|p| p["job"]["limits"]["max_ratio"] = 7.into()));
    assert!(outside(&|p| p["job"]["limits"]["ratio_floor"] = 7.into()));
    assert!(outside(
        &|p| p["job"]["limits"]["max_total_bytes"] = (1u64 << 30 | 1).into()
    ));
    assert!(outside(&|p| {
        p["size"] = serde_json::json!({"slug": "s-8vcpu-16gb", "vcpus": 8,
            "memory_mib": 16384, "disk_gb": 320, "usd_hourly": 0.143});
    }));
    assert!(outside(&|p| {
        p["job"]["shard"] = serde_json::json!({"index": 0, "count": 2, "parent": "r"});
    }));
    assert!(outside(&|p| {
        p.as_object_mut().unwrap().remove("destination");
    }));
}

/// End to end (docs/plans/approval-delegation.md): tonight's real DigitalOcean plan, read by the
/// ingest side's `delegation_facts`, matches a grant the person approved for exactly its values
/// and $1.50; the same plan with one key changed does not, nor one with a larger live cap.
#[test]
fn ingest_digitalocean_delegation_grant_matches_tonights_plan() {
    use pigeon_capabilities::ingest::delegation_facts;
    use pigeon_core::approval_grant::{self as ag, IngestConstraints, Spec};
    let plan = delegable_plan();
    let keys: Vec<String> = (0..14)
        .map(|n| format!("vault/q3/part-{n:02}.zip"))
        .collect();
    let constraints = IngestConstraints {
        connection: "do-example-import".into(),
        keys: ag::normalize_keys(&keys),
        dry_run: false,
        keep_archives: false,
        reopen_kept_archives: Some("all".into()),
        max_live_bytes: 752_000_000_000,
        max_usd: 1.50,
        max_minutes: Some(652),
        allow_continuation: false,
        archive_inflated_gib: Some(96),
        archive_member_gib: Some(64),
        skip_over: Some(16_777_216),
        scratch_gib: Some(256),
    };
    // The grant the agent would propose for it is one the person may approve.
    let now = 1_796_000_000_000i64;
    let spec = Spec {
        tool: "data_ingest_plan".into(),
        instance: "home-a".into(),
        grantee_id: "svc-agent".into(),
        constraints: constraints.clone(),
        expires_ms: now + 12 * 3_600_000,
        uses: 1,
    };
    assert_eq!(ag::validate_spec(&spec, now), Ok(()));

    let facts = delegation_facts(&plan).unwrap();
    assert_eq!(ag::matches(&constraints, "home-a", &facts), Ok(()));
    // Not on another instance.
    assert!(ag::matches(&constraints, "other", &facts).is_err());

    // One key changed: refused, by the keys.
    let mut changed = plan.clone();
    changed["job"]["keys"][3] = "vault/q3/part-99.zip".into();
    let facts = delegation_facts(&changed).unwrap();
    let why = ag::matches(&constraints, "home-a", &facts).unwrap_err();
    assert!(why.contains("keys"), "{why}");

    // A larger live cap: refused.
    let mut bigger = plan.clone();
    bigger["max_live_bytes"] = 752_000_000_001u64.into();
    let facts = delegation_facts(&bigger).unwrap();
    assert!(ag::matches(&constraints, "home-a", &facts).is_err());
}

#[test]
fn data_database_stats_reports_bounded_aggregates_only() {
    use pigeon_ingest::datastore_stats as stats;
    use serde_json::json;

    let main = rusqlite::Connection::open_in_memory().unwrap();
    main.execute_batch(
        "CREATE TABLE index_sightings (name TEXT, bytes BLOB, seen INTEGER, missing TEXT);
         CREATE INDEX stats_fixture_index ON index_sightings (name);
         INSERT INTO index_sightings VALUES ('example/猫', X'010203', 1, NULL);
         INSERT INTO index_sightings VALUES ('x', X'', NULL, NULL);
         CREATE TABLE private_fixture_table (value TEXT);
         INSERT INTO private_fixture_table VALUES ('example/private-object');
         CREATE TABLE browse_run_entries (id INTEGER);",
    )
    .unwrap();
    let catalog = rusqlite::Connection::open_in_memory().unwrap();
    catalog
        .execute_batch("CREATE TABLE browse_history_entries (id INTEGER)")
        .unwrap();

    assert_eq!(
        sql_rows(&main, &stats::present_tables_query()),
        vec![
            json!({"name":"browse_run_entries"}),
            json!({"name":"index_sightings"}),
        ]
    );
    assert_eq!(
        sql_rows(&catalog, &stats::present_tables_query()),
        vec![json!({"name":"browse_history_entries"})]
    );
    let names = sql_rows(&main, &stats::columns_query("index_sightings").unwrap());
    let columns: Vec<_> = names
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    let query = stats::sample_query("index_sightings", &columns, false).unwrap();
    let summary = sql_rows(&main, &query);
    assert_eq!(
        stats::table_stats("index_sightings", summary.first(), None, false),
        json!({
            "table":"index_sightings","row_count":2,"row_count_exact":true,
            "sample_rows":2,"sample_payload_bytes":23,"estimated_payload_bytes":23,
            "payload_basis":"sampled_at_exact_count"
        })
    );
    assert!(stats::sample_query("private_fixture_table", &["value"], false).is_none());
    assert!(stats::sample_query("index_sightings", &["bad\"name"], false).is_none());
    assert!(stats::sample_query("index_sightings", &[], false).is_none());
    assert_eq!(
        stats::table_stats("index_sightings", None, None, false)["row_count"],
        serde_json::Value::Null
    );

    if sql_count(
        &main,
        "SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')",
    ) == 1
    {
        let physical = sql_rows(&main, &stats::dbstat_query());
        let physical = physical
            .iter()
            .find(|row| row["table_name"] == "index_sightings")
            .unwrap();
        let summary = stats::table_stats("index_sightings", summary.first(), Some(physical), false);
        assert!(summary["table_bytes"].as_u64().unwrap() > 0);
        assert!(summary["index_bytes"].as_u64().unwrap() > 0);
    }

    main.execute_batch(&format!(
        "WITH RECURSIVE seq(n) AS (VALUES(0) UNION ALL SELECT n + 1 FROM seq WHERE n < {}) \
         INSERT INTO index_sightings (name) SELECT 'repeat' FROM seq",
        stats::COUNT_LIMIT
    ))
    .unwrap();
    let summary = sql_rows(&main, &query);
    let summary = stats::table_stats("index_sightings", summary.first(), None, false);
    assert_eq!(summary["row_count"], stats::COUNT_LIMIT);
    assert_eq!(summary["row_count_exact"], false);
    assert_eq!(summary["sample_rows"], 32);
    assert_eq!(summary["payload_basis"], "sampled_at_row_count_floor");
    let exact = stats::sample_query("index_sightings", &columns, true).unwrap();
    let summary = sql_rows(&main, &exact);
    let summary = stats::table_stats("index_sightings", summary.first(), None, true);
    assert_eq!(summary["row_count"], stats::COUNT_LIMIT + 3);
    assert_eq!(summary["row_count_exact"], true);
    assert_eq!(summary["sample_rows"], 32);
}

#[test]
fn data_database_pages_distinguish_reclaimed_and_allocated_space() {
    use pigeon_ingest::datastore_stats::{PAGE_PRAGMAS, PageStats};

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA auto_vacuum=NONE;
         CREATE TABLE items (bytes BLOB);
         INSERT INTO items VALUES (zeroblob(65536));",
    )
    .unwrap();
    let pages = || {
        let [count, size, free] = PAGE_PRAGMAS.map(|sql| sql_count(&db, sql) as u64);
        PageStats::validated(count * size, count, size, free).unwrap()
    };
    let before = pages();
    db.execute("DELETE FROM items", []).unwrap();
    let after = pages();
    assert_eq!(before.page_count, after.page_count);
    assert_eq!(before.page_size, after.page_size);
    assert!(after.freelist_count > before.freelist_count);
    assert!(after.used_bytes < before.used_bytes);

    assert!(PageStats::validated(4_097, 1, 4_096, 0).is_none());
    assert!(PageStats::validated(4_096, 1, 4_096, 2).is_none());
    assert!(PageStats::validated(6_000, 2, 3_000, 0).is_none());
    assert!(PageStats::validated(u64::MAX, u64::MAX, 65_536, 0).is_none());
}

#[test]
fn background_catalog_cleanup_admission_replays_only_the_bound_approval() {
    use pigeon_ingest::{
        catalog_cleanup::{Admission, State, admit_start},
        datastore::LEGACY_CATALOG_TABLES,
    };

    let approved = [
        LEGACY_CATALOG_TABLES[0].to_owned(),
        LEGACY_CATALOG_TABLES[1].to_owned(),
    ];
    assert_eq!(
        admit_start::<State>(&approved, None, State::Idle),
        Admission::Start
    );
    assert_eq!(
        admit_start(&approved, Some((&approved, State::Running)), State::Running),
        Admission::Replay(State::Running)
    );
    assert_eq!(
        admit_start(&approved, Some((&approved, State::Done)), State::Running),
        Admission::Replay(State::Done)
    );
    assert_eq!(
        admit_start(&approved[..1], Some((&approved, State::Done)), State::Idle),
        Admission::ApprovalMismatch
    );
    for active in [State::Running, State::PausedForDeletion] {
        assert_eq!(
            admit_start::<State>(&approved, None, active),
            Admission::AlreadyRunning
        );
    }
    for terminal in [State::Done, State::Failed] {
        assert_eq!(
            admit_start::<State>(&approved, None, terminal),
            Admission::Start
        );
    }
}

#[test]
fn mail_manifest_parts_use_the_ingest_index_and_browse_projection() {
    use pigeon_ingest::{browse, browse_run, index, manifest, metrics::Kind, protocol};
    use serde_json::json;

    let run = format!("email-{}", "a".repeat(64));
    let account = "user@example.test";
    let mailbox = "Projects/2026";
    let source = "mail:gmail:Projects/2026";
    let mut raw = archive_case_line(
        "12/47",
        &[],
        None,
        &hash_of(1),
        Verdict::Upload,
        Reason::New,
        false,
        None,
    );
    raw.origin.account = account.into();
    raw.origin.bucket = source.into();
    raw.origin.etag = None;
    raw.origin.mail = Some(manifest::MailOrigin {
        provider: "gmail".into(),
        mailbox: mailbox.into(),
        special_use: Vec::new(),
        location: manifest::MailLocation::Imap {
            uid_validity: 12,
            uid: 47,
        },
    });
    raw.id = manifest::line_id(&raw.origin, &[]);
    raw.mime = "message/rfc822".into();
    raw.kind = Kind::Email;
    let mut attachment = raw.clone();
    attachment.id = manifest::line_id(&attachment.origin, &[0]);
    attachment.sha256 = hash_of(2);
    attachment.r2_key = Some(blob_key(&attachment.sha256));
    attachment.kind = Kind::Text;
    attachment.mime = "text/plain".into();
    attachment.member = Some(manifest::Member {
        parent_sha256: raw.sha256.clone(),
        path: "fixture.txt".into(),
        raw_name: String::new(),
        index: 0,
        depth: 1,
        chain: vec![0],
    });
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(index::SCHEMA).unwrap();
    db.execute_batch(browse::SCHEMA).unwrap();

    let mut failed = raw.clone();
    failed.verdict = Verdict::Failed;
    failed.sha256.clear();
    let failed_part = manifest::part_key(&format!("email-{}", "b".repeat(64)), 0);
    for statement in index::apply_part(&failed_part, &[failed], false, 4) {
        sql_run(&db, &statement);
    }
    assert_eq!(sql_count(&db, "SELECT COUNT(*) FROM index_sightings"), 0);

    for (seq, mut line) in [raw, attachment].into_iter().enumerate() {
        let part = manifest::part_key(&run, seq as u64);
        assert!(
            protocol::parse_event(&json!({
                "action":"PutObject", "object":{"key":part}
            }))
            .unwrap()
            .is_manifest_part
        );
        assert_eq!(browse_run::part_of(&part), Some((run.as_str(), seq as u32)));
        let text = manifest::bound_line(&mut line);
        let decoded: ManifestLine = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, line);
        assert_eq!(
            browse_run::entry(browse_run::Cursor::default(), &decoded, false)["origin"]["mail"]["mailbox"],
            mailbox,
        );
        for _ in 0..2 {
            for statement in index::apply_part(&part, std::slice::from_ref(&decoded), false, 5)
                .into_iter()
                .chain(browse::apply_part(
                    &part,
                    std::slice::from_ref(&decoded),
                    false,
                ))
            {
                sql_run(&db, &statement);
            }
        }
    }

    let account_id = browse::account_id(account);
    let folders = sql_rows(&db, &browse::tree_query(&account_id, None, 5));
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["kind"], "mailbox");
    assert_eq!(folders[0]["name"], mailbox);
    assert_eq!(folders[0]["logical_files"], 2);
    let folder_id = folders[0]["id"].as_str().unwrap();
    assert_eq!(
        sql_rows(&db, &browse::global_top_query("bucket", 5))[0]["id"],
        folder_id
    );
    let messages = sql_rows(&db, &browse::tree_query(folder_id, None, 5));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["kind"], "message");
    assert_eq!(messages[0]["sha256"], hash_of(1));
    let attachments = sql_rows(
        &db,
        &browse::tree_query(messages[0]["id"].as_str().unwrap(), None, 5),
    );
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["sha256"], hash_of(2));
    assert_eq!(attachments[0]["name"], "fixture.txt");
    let indexed = sql_rows(&db, &browse::indexed_file_paths(&hash_of(2), true, 0, 5));
    assert_eq!(indexed.len(), 1);
    assert_eq!(indexed[0]["bucket"], source);
    assert_eq!(indexed[0]["parent_sha256"], hash_of(1));
    assert_eq!(indexed[0]["run"], run);
}
