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
