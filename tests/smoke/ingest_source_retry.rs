//! Source reads tried again after a throttling or transient answer
//! (src/ingest-runner/src/source_retry.rs): a DigitalOcean Spaces run answered bursts of GETs
//! with HTTP 503 and failed 4,297 of 51,000 files, one for each 503.

use super::*;
use pigeon_core::s3::parse_keys;
use pigeon_ingest_runner::S3Source;
use pigeon_ingest_runner::pigeon_ingest::Error;
use pigeon_ingest_runner::pigeon_ingest::engine::Source;
use pigeon_ingest_runner::pigeon_ingest::timing::{SourceRetries, Timings};
use pigeon_ingest_runner::source_retry::{Failure, Policy, Retrier, Sleeper, Verdict};
use std::io::Read;
use std::sync::{Arc, Mutex};

/// A clock that moves only when slept on (or not at all, `frozen`), recording each sleep.
#[derive(Default)]
struct FakeClock {
    now: Mutex<u64>,
    slept: Mutex<Vec<u64>>,
    frozen: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<FakeClock>);

impl Sleeper for Fake {
    fn now_ms(&self) -> u64 {
        *self.0.now.lock().unwrap()
    }
    fn sleep(&self, ms: u64) {
        if !self.0.frozen {
            *self.0.now.lock().unwrap() += ms;
        }
        self.0.slept.lock().unwrap().push(ms);
    }
}

impl Fake {
    fn frozen() -> Self {
        Self(Arc::new(FakeClock {
            frozen: true,
            ..Default::default()
        }))
    }
    fn slept(&self) -> Vec<u64> {
        self.0.slept.lock().unwrap().clone()
    }
    fn retrier(&self) -> Retrier {
        Retrier::new(Policy::default(), Box::new(self.clone()))
    }
}

fn source(base: &str, clock: &Fake) -> S3Source {
    S3Source::new(
        base,
        "us-east-1",
        "src",
        "",
        parse_keys("AKIDTEST:SECRETSECRET").unwrap(),
    )
    .with_retry(clock.retrier())
}

/// Object GETs of `key` in bucket `src` the fake has seen.
fn gets(state: &IngestRunnerShared, key: &str) -> usize {
    let path = format!("/src/{key}");
    state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|r| r.method == "GET" && r.target == path)
        .count()
}

fn put(state: &IngestRunnerShared, key: &str, bytes: &[u8]) {
    state.lock().unwrap().objects.insert(
        key.into(),
        IngestRunnerObject {
            bytes: bytes.to_vec(),
            headers: vec![],
        },
    );
}

fn script(state: &IngestRunnerShared, answers: &[(u16, Option<&str>, &'static str)]) {
    let mut st = state.lock().unwrap();
    for (code, retry_after, name) in answers {
        let headers = retry_after
            .map(|v| vec![("retry-after".to_string(), v.to_string())])
            .unwrap_or_default();
        st.scripted.push_back((*code, headers, name));
    }
}

/// A 503 (`SlowDown`, `Retry-After: 3`) and then a 500 are each tried again, and the object
/// reads whole; the retries are counted and the `Retry-After` is honoured.
#[test]
fn ingest_source_retries_a_503_then_reads_the_object() {
    let (base, state) = ingest_runner_fake_s3();
    let clock = Fake::default();
    let src = source(&base, &clock);
    put(&state, "a.txt", b"the bytes of a");
    script(
        &state,
        &[(503, Some("3"), "SlowDown"), (500, None, "InternalError")],
    );

    let mut got = Vec::new();
    src.open("a.txt").unwrap().read_to_end(&mut got).unwrap();
    assert_eq!(got, b"the bytes of a");
    assert_eq!(gets(&state, "a.txt"), 3);
    let slept = clock.slept();
    assert_eq!(slept.len(), 2, "{slept:?}");
    assert!(slept[0] >= 3_000 && slept[0] <= 20_000, "{slept:?}");
    assert!(slept[1] >= 1_000 && slept[1] <= 2_000, "{slept:?}");
    let stats = src.source_retries();
    assert_eq!(
        (stats.retries, stats.throttled, stats.gave_up),
        (2, 1, 0),
        "{stats:?}"
    );
    assert_eq!(stats.wait_ms, slept.iter().sum::<u64>());

    // Without throttling nothing waits.
    let mut got = Vec::new();
    src.open("a.txt").unwrap().read_to_end(&mut got).unwrap();
    assert_eq!(clock.slept().len(), 2);
}

/// A 503 that does not end fails the file after six tries and under a minute of (fake) waits,
/// with the same words as before; the engine's own next try of that file is a single request;
/// a 404 is never tried again; a long `Retry-After` is held to the caps.
#[test]
fn ingest_source_gives_up_on_a_persistent_503_after_its_cap() {
    let (base, state) = ingest_runner_fake_s3();
    let clock = Fake::default();
    let src = source(&base, &clock);
    put(&state, "b.txt", b"never read");
    script(&state, &[(503, None, "SlowDown"); 7]);

    let error = src.open("b.txt").err().expect("the read fails").to_string();
    assert!(
        error.starts_with("source: cannot read b.txt: S3 503 SlowDown"),
        "{error}"
    );
    assert!(error.contains("after 6 tries"), "{error}");
    assert_eq!(gets(&state, "b.txt"), 6);
    let slept = clock.slept();
    assert_eq!(slept.len(), 5, "{slept:?}");
    assert!(slept.iter().all(|&ms| ms <= 20_000), "{slept:?}");
    assert!(slept.iter().sum::<u64>() <= 60_000, "{slept:?}");
    let stats = src.source_retries();
    assert_eq!((stats.retries, stats.gave_up), (5, 1), "{stats:?}");

    // The engine tries a failed file again: once, with no more waits.
    let error = src.open("b.txt").err().expect("still failing").to_string();
    assert!(error.contains("retries were spent"), "{error}");
    assert_eq!(gets(&state, "b.txt"), 7);
    assert_eq!(clock.slept().len(), 5);

    // A 404 is an answer, not a hiccup.
    let error = src
        .open("missing.txt")
        .err()
        .expect("no such key")
        .to_string();
    assert!(error.contains("404"), "{error}");
    assert_eq!(gets(&state, "missing.txt"), 1);
    assert_eq!(clock.slept().len(), 5);
    assert_eq!(src.source_retries().retries, 5);

    // An hour's Retry-After: each wait held to 20 s and the read to a minute of waiting.
    let clock = Fake::default();
    let src = source(&base, &clock);
    put(&state, "c.txt", b"c");
    script(&state, &[(429, Some("3600"), "TooManyRequests"); 6]);
    assert!(src.open("c.txt").is_err());
    let slept = clock.slept();
    assert_eq!(slept, [20_000, 20_000, 20_000]);
    assert_eq!(gets(&state, "c.txt"), 4);
    state.lock().unwrap().scripted.clear();
}

/// A throttling answer holds every thread's next request for a moment (2 s at most), so a
/// burst eases off together; a refusal is never tried again.
#[test]
fn ingest_source_throttling_pauses_every_read_briefly() {
    let clock = Fake::frozen();
    let retry = clock.retrier();
    let throttled = || Failure {
        error: Error::Source("the source provider refused the signed download: HTTP 503".into()),
        verdict: Verdict::Throttled,
        retry_after_ms: None,
    };
    let mut tries = 0;
    let read = retry.run(Some("x"), || {
        tries += 1;
        if tries == 1 {
            Err(throttled())
        } else {
            Ok(tries)
        }
    });
    assert_eq!(read.unwrap(), 2);
    // Its own backoff, then the shared pause it set (the clock does not move).
    let slept = clock.slept();
    assert_eq!(slept.len(), 2, "{slept:?}");
    assert!((500..=1_000).contains(&slept[0]), "{slept:?}");
    assert_eq!(slept[1], slept[0].min(2_000));

    // Another object's first request waits out the pause too; a 404 is not tried again.
    let mut tries = 0;
    let error = retry
        .run(Some("y"), || -> Result<(), Failure> {
            tries += 1;
            Err(Failure::fatal(Error::Source(
                "the source provider refused the signed download: HTTP 404".into(),
            )))
        })
        .unwrap_err();
    assert_eq!(tries, 1);
    assert_eq!(
        error.to_string(),
        "source: the source provider refused the signed download: HTTP 404"
    );
    assert_eq!(clock.slept().len(), 3);
    assert!(clock.slept()[2] <= 2_000);
    assert_eq!(retry.stats().throttled, 1);
}

/// `source_retries` in a status's timings: absent while zero, so older readers and older
/// statuses agree; added up across sessions and shards.
#[test]
fn ingest_source_retries_in_timings_are_backward_compatible() {
    let quiet = serde_json::to_value(Timings::default()).unwrap();
    assert!(quiet.get("source_retries").is_none());
    let back: Timings = serde_json::from_value(quiet).unwrap();
    assert_eq!(back, Timings::default());

    let a = Timings {
        source_retries: SourceRetries {
            retries: 3,
            throttled: 2,
            wait_ms: 4_500,
            gave_up: 1,
        },
        ..Timings::default()
    };
    let wire = serde_json::to_value(&a).unwrap();
    assert_eq!(wire["source_retries"]["retries"], 3);
    assert_eq!(serde_json::from_value::<Timings>(wire).unwrap(), a);
    let mut b = a.clone();
    b.merge(&a);
    assert_eq!(b.source_retries.retries, 6);
    assert_eq!(b.source_retries.wait_ms, 9_000);
    assert_eq!(b.source_retries.gave_up, 2);
}

/// A whole run on the runner (S3 source, R2 destination, the real clock): an object answered
/// 503 once is read on its next try, nothing fails, and the run's timings count the retry.
#[test]
fn ingest_runner_run_reads_through_a_503() {
    use pigeon_ingest::manifest::{RunState, Status, status_key};
    use std::sync::atomic::AtomicBool;

    let (base, state) = ingest_runner_fake_s3();
    put(&state, "one.txt", b"the first file");
    put(&state, "two.txt", b"the second file");
    script(&state, &[(503, None, "SlowDown")]);
    let spool = std::env::temp_dir().join(format!(
        "pigeon-smoke-ingest-source-retry-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&spool);
    std::fs::create_dir_all(&spool).unwrap();
    let job = json!({
        "run": "source-retry", "instance": "example", "dry_run": false,
        "source": {"kind": "s3", "account": "digitalocean:test", "endpoint": base,
                   "region": "tor1", "bucket": "src", "prefix": ""},
        "dest": {"endpoint": base, "bucket": "dest"},
        "keep_archives": true, "fingerprints": false,
        "limits": pigeon_ingest::archive::Limits::default(), "threads": 1,
        "commit": "c".repeat(40),
    });
    let stop = AtomicBool::new(false);
    let spool_dir = spool.to_string_lossy().into_owned();
    let ended = pigeon_ingest_runner::run_job(
        &|name| match name {
            "INGEST_JOB" => Some(job.to_string()),
            "SOURCE_KEYS" | "DEST_KEYS" => Some("test-id:test-secret".into()),
            "SPOOL_DIR" => Some(spool_dir.clone()),
            _ => None,
        },
        &stop,
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&spool);
    assert_eq!(ended, RunState::Done);
    let status: Status = {
        let st = state.lock().unwrap();
        serde_json::from_slice(&st.objects[&status_key("source-retry")].bytes).unwrap()
    };
    assert_eq!(status.counters.failed, 0, "{:?}", status.log);
    // The fake keeps one object map for all buckets, so the run's own status object is listed
    // and read too: two files at least, every one uploaded.
    let c = &status.counters;
    assert!(c.files >= 2 && c.uploaded == c.files, "{c:?}");
    let retries = status.timings.expect("timings").source_retries;
    assert_eq!(
        (retries.retries, retries.throttled, retries.gave_up),
        (1, 1, 0)
    );
}

// ---- the managed source and destination against a fake Data Worker ----

use pigeon_ingest_runner::pigeon_ingest::source_credentials as wire;

/// A request the fake Data Worker saw: its path, its operation header (`put-many`, `put-blob`,
/// ...), and its body.
struct WorkerCall {
    path: String,
    op: String,
    body: Vec<u8>,
}

/// What the fake Data Worker keeps: the operations it was asked for and the answers scripted
/// for the next calls of each, given before it answers as the real one would.
#[derive(Default)]
struct WorkerState {
    calls: Vec<String>,
    scripted: std::collections::HashMap<String, std::collections::VecDeque<(u16, String)>>,
    /// `put-many`: the next replies' per-item answers (status, error), by position; 201 after.
    items: std::collections::VecDeque<Vec<(u16, &'static str)>>,
}

type Worker = Arc<Mutex<WorkerState>>;

impl WorkerState {
    fn script(&mut self, op: &str, status: u16, body: &str) {
        self.scripted
            .entry(op.to_string())
            .or_default()
            .push_back((status, body.to_string()));
    }
    fn count(&self, op: &str) -> usize {
        self.calls.iter().filter(|c| *c == op).count()
    }
}

/// Starts a plain-HTTP server on the loopback answering each request with `answer`; its base.
fn serve(answer: impl Fn(WorkerCall) -> (u16, String) + Send + Sync + 'static) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || {
                let Ok(mut out) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (mut len, mut op) = (0usize, String::new());
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).unwrap_or(0) == 0 {
                            return;
                        }
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            match k.to_ascii_lowercase().as_str() {
                                "content-length" => len = v.trim().parse().unwrap_or(0),
                                "x-pigeon-ingest-operation" => op = v.trim().to_string(),
                                _ => {}
                            }
                        }
                    }
                    let mut body = vec![0u8; len];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let (status, reply) = answer(WorkerCall { path, op, body });
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\n\r\n",
                        reply.len()
                    );
                    if out.write_all(head.as_bytes()).is_err()
                        || out.write_all(reply.as_bytes()).is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    base
}

/// The run grant (limited to `prefix`) and the bound source (bucket `src`) the fake Data Worker
/// signs for.
fn grant_and_bound(prefix: &str) -> (wire::RunGrant, wire::Bound) {
    let reference = wire::Reference {
        name: "spaces".into(),
        scope: "a".repeat(43),
        generation: "b".repeat(43),
    };
    let grant = wire::RunGrant {
        instance: "example".into(),
        run: "run".into(),
        reference: reference.clone(),
        prefix: prefix.into(),
        keys: None,
        issued_ms: 0,
        expires_ms: 60_000,
    };
    let bound = wire::Bound {
        reference,
        slot: "INGEST_SRC_example".into(),
        provider: "digitalocean".into(),
        owner: None,
        region: "tor1".into(),
        bucket: "src".into(),
        prefix: String::new(),
    };
    (grant, bound)
}

/// A fake owning Data Worker for the run's source, as `source_credentials::runner_read` answers:
/// a listing of the fake S3's objects read through ListObjectsV2 XML (escaped as providers
/// escape it, an apostrophe as `&#39;`), and presigned GETs of the fake S3 at `s3`, one or a
/// batch, each key checked with [`wire::key_refusal`] and refused with its reason code.
/// `get_many: false` answers a batch 400, as an older Data Worker does.
fn fake_source_worker(
    s3: &str,
    objects: &IngestRunnerShared,
    prefix: &str,
    get_many: bool,
) -> (String, Worker) {
    use pigeon_core::s3;
    let worker: Worker = Arc::default();
    let (grant, bound) = grant_and_bound(prefix);
    let endpoint = s3::Endpoint {
        base: s3.to_string(),
        region: bound.region.clone(),
    };
    let keys = parse_keys("AKIDTEST:SECRETSECRET").unwrap();
    let (state, objects) = (Arc::clone(&worker), Arc::clone(objects));
    let base = serve(move |call| {
        assert_eq!(call.path, wire::RUN_PATH);
        let read: wire::Read = serde_json::from_slice(&call.body).unwrap();
        let op = match &read {
            wire::Read::List { .. } => "list",
            wire::Read::Head { .. } => "head",
            wire::Read::Get { .. } => "get",
            wire::Read::GetMany { .. } => "get_many",
        };
        {
            let mut st = state.lock().unwrap();
            st.calls.push(op.into());
            if let Some(answer) = st.scripted.get_mut(op).and_then(|q| q.pop_front()) {
                return answer;
            }
        }
        let refuse = |code: &str| {
            let error = format!("{code}: the object key cannot be signed");
            (403, json!({ "error": error }).to_string())
        };
        let sign = |key: &str| {
            let path = s3::object_path(&bound.bucket, key);
            s3::presign_get(&endpoint, &path, &keys, "20261201T000000Z", 60).unwrap()
        };
        match read {
            wire::Read::List { after, .. } => {
                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                for (key, object) in objects.lock().unwrap().objects.iter() {
                    if !key.starts_with(&grant.prefix)
                        || after.as_deref().is_some_and(|a| key.as_str() <= a)
                    {
                        continue;
                    }
                    let escaped = key
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                        .replace('\'', "&#39;")
                        .replace('\r', "&#13;");
                    xml.push_str(&format!(
                        "<Contents><Key>{escaped}</Key><Size>{}</Size><ETag>\"e\"</ETag>\
                         <LastModified>2026-12-01T00:00:00.000Z</LastModified></Contents>",
                        object.bytes.len()
                    ));
                }
                xml.push_str("</ListBucketResult>");
                let listing = s3::parse_list_objects(&xml).unwrap();
                (200, serde_json::to_string(&listing).unwrap())
            }
            wire::Read::Head { key } => match wire::key_refusal(&grant, &bound, &key) {
                Some(code) => refuse(code),
                None => {
                    let state = objects.lock().unwrap();
                    let object = state.objects.get(&key).map(|object| s3::Object {
                        key,
                        size: object.bytes.len() as u64,
                        etag: "e".into(),
                        last_modified: "2026-12-01T00:00:00.000Z".into(),
                    });
                    (200, serde_json::to_string(&object).unwrap())
                }
            },
            wire::Read::Get { key } => match wire::key_refusal(&grant, &bound, &key) {
                Some(code) => refuse(code),
                None => (200, json!({ "url": sign(&key) }).to_string()),
            },
            wire::Read::GetMany { .. } if !get_many => {
                (400, json!({ "error": "invalid source read" }).to_string())
            }
            wire::Read::GetMany { keys: wanted } => {
                match wanted
                    .iter()
                    .find_map(|k| wire::key_refusal(&grant, &bound, k))
                {
                    Some(code) => refuse(code),
                    None => {
                        let urls: Vec<String> = wanted.iter().map(|k| sign(k)).collect();
                        (200, json!({ "urls": urls }).to_string())
                    }
                }
            }
        }
    });
    (base, worker)
}

fn managed_source(worker: &str, s3: &str, clock: &Fake) -> pigeon_ingest_runner::ManagedSource {
    pigeon_ingest_runner::ManagedSource::new(
        wire::RunnerSource {
            origin: "https://example-data.example.workers.dev".into(),
            grant: "read-grant".into(),
        },
        "https://tor1.digitaloceanspaces.com",
        "src",
    )
    .unwrap()
    .on_loopback_for_tests(worker, s3)
    .with_retry(clock.retrier())
}

/// Keys that need care in a signed path each list, sign and read through the owning Data Worker
/// (batched, and one at a time): Unicode in both normal forms, spaces, `+`, `#`, `%`, `?`, an
/// apostrophe (listed as `&#39;`), `&`, a C1 control, and ASCII controls: macOS's `Icon\r` (a
/// folder's custom icon, listed as `&#13;`; a DigitalOcean run failed 32 such keys twice over), a
/// tab. A key that cannot be signed says why with a reason code, never the key: a dot segment is
/// refused by the runner before it asks, a key outside the run's prefix by the Data Worker
/// (HTTP 403).
#[test]
fn ingest_managed_source_signs_and_reads_awkward_keys() {
    let awkward = [
        "awkward/caf\u{e9}.txt",
        "awkward/cafe\u{301}.txt",
        "awkward/with space.txt",
        "awkward/a+b=c.txt",
        "awkward/hash#1.txt",
        "awkward/100%.txt",
        "awkward/what?.txt",
        "awkward/it's.txt",
        "awkward/fish & chips.txt",
        "awkward/\u{65e5}\u{672c}/\u{30d5}\u{30a1}\u{30a4}\u{30eb}.txt",
        "awkward/l\u{92}article.jpg",
        "awkward/Folder/Icon\r",
        "awkward/tab\there.txt",
    ];
    let (s3, objects) = ingest_runner_fake_s3();
    for (i, key) in awkward.iter().enumerate() {
        put(&objects, key, format!("bytes {i}").as_bytes());
    }
    put(&objects, "awkward/a/../b", b"a dot segment");
    put(&objects, "elsewhere.txt", b"outside the run");
    for get_many in [true, false] {
        let (worker, seen) = fake_source_worker(&s3, &objects, "awkward/", get_many);
        let clock = Fake::default();
        let src = managed_source(&worker, &s3, &clock);
        let page = src.list(None, None).unwrap();
        let listed: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
        for key in awkward {
            assert!(listed.contains(&key), "{key:?} not listed: {listed:?}");
        }
        for (i, key) in awkward.iter().enumerate() {
            let mut got = String::new();
            src.open(key)
                .unwrap_or_else(|e| panic!("{key:?}: {e}"))
                .read_to_string(&mut got)
                .unwrap();
            assert_eq!(got, format!("bytes {i}"), "{key:?}");
        }
        {
            let st = seen.lock().unwrap();
            if get_many {
                assert!(st.count("get_many") >= 1, "{:?}", st.calls);
                assert_eq!(st.count("get"), 0, "{:?}", st.calls);
            } else {
                assert_eq!(st.count("get"), awkward.len(), "{:?}", st.calls);
            }
        }
        let dots = src.open("awkward/a/../b").err().unwrap().to_string();
        assert_eq!(
            dots,
            "source: the owning Data Worker cannot sign this source key (dot_segment)"
        );
        let outside = src.open("elsewhere.txt").err().unwrap().to_string();
        assert!(
            outside.contains("refused a source read (HTTP 403: outside_prefix"),
            "{outside}"
        );
        assert!(!outside.contains("elsewhere"), "{outside}");
        assert!(clock.slept().is_empty(), "nothing was tried again");
    }
    let (grant, bound) = grant_and_bound("awkward/");
    for (key, code) in [
        ("awkward/Icon\r", None),
        ("awkward/../secret", Some("dot_segment")),
        ("awkward/nul\0", Some("nul_character")),
        ("elsewhere.txt", Some("outside_prefix")),
        ("", Some("empty_key")),
        ("awkward/it's.txt", None),
    ] {
        assert_eq!(wire::key_refusal(&grant, &bound, key), code, "{key:?}");
    }
}

/// A single-key signing the Data Worker answers 503 (and a listing answered 502) is tried again
/// and the object read; the retries count in `source_retries`. A 403 fails at once, its status
/// and reason in the error.
#[test]
fn ingest_managed_source_retries_a_busy_data_worker() {
    let (s3, objects) = ingest_runner_fake_s3();
    put(&objects, "run/one.txt", b"one");
    let (worker, seen) = fake_source_worker(&s3, &objects, "run/", false);
    {
        let mut st = seen.lock().unwrap();
        st.script("list", 502, "error code: 502");
        st.script(
            "get",
            503,
            r#"{"error":"source_key_unavailable: the approved source generation is unavailable"}"#,
        );
    }
    let clock = Fake::default();
    let src = managed_source(&worker, &s3, &clock);
    assert_eq!(src.list(None, None).unwrap().objects.len(), 1);
    let mut got = Vec::new();
    src.open("run/one.txt")
        .unwrap()
        .read_to_end(&mut got)
        .unwrap();
    assert_eq!(got, b"one");
    let stats = src.source_retries();
    assert_eq!(
        (stats.retries, stats.throttled, stats.gave_up),
        (2, 1, 0),
        "{stats:?}"
    );
    assert_eq!(seen.lock().unwrap().count("get"), 2);

    seen.lock().unwrap().script(
        "get",
        403,
        r#"{"error":"source_scope_changed: source scope changed"}"#,
    );
    put(&objects, "run/two.txt", b"two");
    let error = src.open("run/two.txt").err().unwrap().to_string();
    assert_eq!(
        error,
        "source: the owning Data Worker refused a source read \
         (HTTP 403: source_scope_changed: source scope changed)"
    );
    assert_eq!(seen.lock().unwrap().count("get"), 3);
    assert_eq!(src.source_retries().retries, 2);
}

/// A fake Data Worker destination: `put-many` and `put-blob` stored (201), each answer scripted
/// first where one is.
fn fake_destination_worker() -> (String, Worker) {
    use pigeon_ingest_runner::pigeon_ingest::managed_destination as dw;
    let worker: Worker = Arc::default();
    let state = Arc::clone(&worker);
    let base = serve(move |call| {
        assert_eq!(call.path, dw::PATH);
        let mut st = state.lock().unwrap();
        st.calls.push(call.op.clone());
        if let Some(answer) = st.scripted.get_mut(&call.op).and_then(|q| q.pop_front()) {
            return answer;
        }
        match call.op.as_str() {
            "put-many" => {
                let n = dw::decode_put_many(&call.body).unwrap().len();
                let scripted = st.items.pop_front().unwrap_or_default();
                let results: Vec<dw::PutResult> = (0..n)
                    .map(|i| match scripted.get(i) {
                        Some((status, error)) => dw::PutResult::refused(*status, error),
                        None => dw::PutResult {
                            status: 201,
                            created: true,
                            error: None,
                        },
                    })
                    .collect();
                let reply = dw::PutManyReply { results };
                (200, serde_json::to_string(&reply).unwrap())
            }
            "put-blob" => (201, json!({ "created": true }).to_string()),
            _ => (404, json!({ "error": "not found" }).to_string()),
        }
    });
    (base, worker)
}

/// Managed-destination writes the Data Worker answered busy are tried again: an item of a
/// `put-many` reply answered 503 `run write budget is busy`, a whole `put-many` answered 503,
/// and a single `put-blob` answered 503 (Cloudflare's 1102), each then stored; the retries count
/// in `destination_retries`. A 403 fails at once; a 429 is the run's budget spent.
#[test]
fn ingest_managed_destination_retries_a_busy_run_budget() {
    use pigeon_ingest_runner::ManagedDest;
    use pigeon_ingest_runner::pigeon_ingest::engine::Dest;
    use pigeon_ingest_runner::pigeon_ingest::managed_destination::Destination;
    let (worker, seen) = fake_destination_worker();
    let clock = Fake::default();
    let dest = ManagedDest::new(Destination {
        origin: "https://example-data.example.workers.dev".into(),
        grant: "write-grant".into(),
    })
    .unwrap()
    .on_loopback_for_tests(&worker)
    .with_retry(clock.retrier());
    let write = |bytes: &[u8]| {
        let metrics = ingest_runner_metrics(bytes);
        let key = pigeon_ingest_runner::pigeon_ingest::blob_key(&metrics.sha256);
        dest.put_blob(&key, &mut &bytes[..], bytes.len() as u64, &metrics)
    };
    let script = |op: &str, status: u16, body: &str| seen.lock().unwrap().script(op, status, body);
    let item = |status: u16, error: &'static str| {
        seen.lock().unwrap().items.push_back(vec![(status, error)])
    };
    let count = |op: &str| seen.lock().unwrap().count(op);

    // One item of the batch is busy: it goes again.
    item(503, "run write budget is busy");
    write(b"first").unwrap();
    assert_eq!(count("put-many"), 2);
    // The whole batch request is busy.
    script("put-many", 503, r#"{"error":"run write budget is busy"}"#);
    write(b"second").unwrap();
    assert_eq!(count("put-many"), 4);
    let stats = dest.destination_retries();
    assert_eq!(
        (stats.retries, stats.throttled, stats.gave_up),
        (2, 2, 0),
        "{stats:?}"
    );
    assert_eq!(stats.wait_ms, clock.slept().iter().sum::<u64>());

    // A refused batch item fails at once, with its status and reason; a 429 is the budget spent.
    item(403, "payload write outside grant");
    let error = write(b"third").err().unwrap().to_string();
    assert_eq!(
        error,
        "destination: managed destination refused HTTP 403: payload write outside grant"
    );
    assert_eq!(count("put-many"), 5);
    item(429, "run write budget exhausted");
    assert!(matches!(write(b"fourth"), Err(Error::Exhausted)));
    assert_eq!(count("put-many"), 6);

    // A Data Worker without put-many: single writes, a 1102 tried again, a 403 not.
    script("put-many", 404, r#"{"error":"not found"}"#);
    script("put-blob", 503, "error code: 1102");
    write(b"fifth").unwrap();
    assert_eq!(count("put-blob"), 2);
    script(
        "put-blob",
        403,
        r#"{"error":"payload write outside grant"}"#,
    );
    let error = write(b"sixth").err().unwrap().to_string();
    assert_eq!(
        error,
        "destination: managed destination refused HTTP 403: payload write outside grant"
    );
    assert_eq!(count("put-blob"), 3);
    assert_eq!(dest.destination_retries().retries, 3);

    // In the run's timings: absent while zero, like `source_retries`.
    let quiet = serde_json::to_value(Timings::default()).unwrap();
    assert!(quiet.get("destination_retries").is_none());
    let timings = Timings {
        destination_retries: dest.destination_retries(),
        ..Timings::default()
    };
    let wire = serde_json::to_value(&timings).unwrap();
    assert_eq!(wire["destination_retries"]["retries"], 3);
    assert_eq!(serde_json::from_value::<Timings>(wire).unwrap(), timings);
}
