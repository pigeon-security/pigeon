//! Reads the environment, builds the source, destination and spool, and runs the job.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pigeon_core::s3::{Keys, parse_keys};
use pigeon_ingest::container_job::{check_runner_revision, valid_run};
use pigeon_ingest::engine::{Clock, Dest, Run, Source, run_last};
use pigeon_ingest::managed_destination as managed;
use pigeon_ingest::manifest::{DestSpec, JobSpec, RunState, SourceSpec, Status, status_key};
use pigeon_ingest::source_credentials as sources;
use pigeon_ingest::watch::{self, Watch};

use crate::{DirSpool, LocalSource, R2Dest, S3Source};

/// The default spool budget: 50 GiB.
const DEFAULT_SPOOL_BYTES: u64 = 50 * 1024 * 1024 * 1024;

/// The wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        crate::client::now_ms() as i64
    }

    fn now_us(&self) -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn pause(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// The default budget for files staged in memory: 3 GiB of a `standard-4`'s 12 GiB.
const DEFAULT_MEMORY_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// The largest file staged in memory: the managed destination's single-write limit.
const MEMORY_LIMIT: u64 = 16 * 1024 * 1024;

fn keys(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Result<Keys, String> {
    let value = env(name).ok_or_else(|| format!("{name} is not set"))?;
    parse_keys(&value).map_err(|e| format!("{name}: {e}"))
}

fn destination(
    env: &dyn Fn(&str) -> Option<String>,
    legacy: Option<&DestSpec>,
) -> Result<Box<dyn Dest>, String> {
    if let Some(raw) = env(managed::ENV) {
        let grant = serde_json::from_str(&raw).map_err(|_| "invalid managed destination")?;
        return Ok(Box::new(
            crate::managed_dest::ManagedDest::new(grant).map_err(|error| error.to_string())?,
        ));
    }
    let legacy = legacy.ok_or("INGEST_JOB has no usable destination")?;
    Ok(Box::new(R2Dest::new(
        &legacy.endpoint,
        &legacy.bucket,
        keys(env, "DEST_KEYS")?,
    )))
}

fn record_startup_failure(
    env: &dyn Fn(&str) -> Option<String>,
    job_json: &str,
    started_ms: i64,
    error: &str,
) {
    let Ok(job) = serde_json::from_str::<serde_json::Value>(job_json) else {
        return;
    };
    let Some(run) = job["run"].as_str().filter(|run| valid_run(run)) else {
        return;
    };
    // A managed grant independently authorizes the exact run. For legacy S3, require the
    // complete job before using its destination to sign any request with the reusable key.
    let legacy = if env(managed::ENV).is_none() {
        let Ok(full) = serde_json::from_str::<JobSpec>(job_json) else {
            return;
        };
        Some(full.dest)
    } else {
        None
    };
    let Ok(dest) = destination(env, legacy.as_ref()) else {
        return;
    };
    let dry_run = job["dry_run"].as_bool().unwrap_or(false);
    let status = Status::startup_failed(run, dry_run, started_ms, SystemClock.now_ms(), error);
    if let Ok(body) = serde_json::to_vec(&status) {
        let _ = dest.put_object(&status_key(run), &body, "application/json");
    }
}

/// Reports a startup error from the executable before it enters the job loop.
pub fn report_startup_failure(env: &dyn Fn(&str) -> Option<String>, error: &'static str) {
    if let Some(job) = env("INGEST_JOB") {
        record_startup_failure(env, &job, SystemClock.now_ms(), error);
    }
}

/// Runs the job named by the environment until it is done or `stop` is set. An error
/// never holds a key.
pub fn run_job(
    env: &dyn Fn(&str) -> Option<String>,
    stop: &AtomicBool,
) -> Result<RunState, String> {
    let started_ms = SystemClock.now_ms();
    let job_json = env("INGEST_JOB").ok_or("INGEST_JOB is not set")?;
    let startup = (|| {
        let job: JobSpec =
            serde_json::from_str(&job_json).map_err(|_| "INGEST_JOB is not a valid job")?;
        if env("INGEST_REQUIRE_REVISION").as_deref() == Some("1") {
            check_runner_revision(option_env!("PIGEON_COMMIT"), &job.commit)?;
        }
        let source: Box<dyn Source> = match &job.source {
            SourceSpec::S3 {
                endpoint,
                region,
                bucket,
                prefix,
                ..
            } => match env(sources::RUN_ENV) {
                Some(raw) => {
                    let source =
                        serde_json::from_str(&raw).map_err(|_| "invalid owning-account source")?;
                    Box::new(
                        crate::managed_source::ManagedSource::new(source, endpoint, bucket)
                            .map_err(|error| error.to_string())?,
                    )
                }
                None => Box::new(S3Source::new(
                    endpoint,
                    region,
                    bucket,
                    prefix,
                    keys(env, "SOURCE_KEYS")?,
                )),
            },
            SourceSpec::Local { root, .. } => Box::new(LocalSource::new(PathBuf::from(root))),
        };
        let dest = destination(env, Some(&job.dest))?;
        let budget = match env("SPOOL_BYTES") {
            Some(v) => v
                .trim()
                .parse::<u64>()
                .map_err(|_| "SPOOL_BYTES is not a number".to_string())?,
            None => DEFAULT_SPOOL_BYTES,
        };
        let memory = match env("SPOOL_MEMORY_BYTES") {
            Some(v) => v
                .trim()
                .parse::<u64>()
                .map_err(|_| "SPOOL_MEMORY_BYTES is not a number".to_string())?,
            None => DEFAULT_MEMORY_BYTES,
        };
        let dir = env("SPOOL_DIR").unwrap_or_else(|| "/spool".into());
        let spool = DirSpool::new(PathBuf::from(dir), budget)
            .map_err(|_| "the ingest spool directory could not be prepared")?
            .with_memory(MEMORY_LIMIT, memory);
        Ok::<_, String>((job, source, dest, spool, budget))
    })();
    let (job, source, dest, spool, budget) = startup.inspect_err(|error| {
        record_startup_failure(env, &job_json, started_ms, error);
    })?;
    // Stop shortly before the approved run time ends, so the run checkpoints and ends `stopped`
    // (and can be continued) rather than being killed by its host.
    let stop_at = job.stop_at_ms(SystemClock.now_ms());
    let finished = AtomicBool::new(false);
    let watch = Arc::new(Watch::new(SystemClock.now_ms(), true));
    let exact = job.keys.is_some();
    {
        // A panic anywhere is a log line (kept for the failed status), not only stderr: the
        // engine answers it as a failed file and carries on (docs/plans/ingest-stall.md).
        let watch = Arc::clone(&watch);
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            if exact {
                watch.log(&format!("a thread panicked{at}"));
                return;
            }
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            watch.log(&format!(
                "a thread panicked{at}: {}",
                pigeon_ingest::managed_destination::safe_detail(&message)
            ));
            default(info);
        }));
    }
    watch.log(&format!(
        "run started: {} worker threads, spool {} MB, of which {} MB usable now",
        job.threads,
        budget / 1_000_000,
        pigeon_ingest::engine::Spool::capacity(&spool) / 1_000_000
    ));
    let report = std::thread::scope(|scope| {
        if let Some(at) = stop_at {
            let finished = &finished;
            scope.spawn(move || {
                while !finished.load(Ordering::SeqCst) {
                    if SystemClock.now_ms() >= at {
                        stop.store(true, Ordering::SeqCst);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        }
        {
            let (finished, watch, dest, run_id) = (&finished, &watch, dest.as_ref(), &job.run);
            scope.spawn(move || monitor(watch, dest, run_id, finished, exact));
        }
        // The runner's session is its run's last: a failed one writes its report too.
        let report = run_last(&Run {
            job: &job,
            source: source.as_ref(),
            dest: dest.as_ref(),
            spool: &spool,
            clock: &SystemClock,
            stop,
            watch: Some(Arc::clone(&watch)),
        });
        finished.store(true, Ordering::SeqCst);
        report
    })
    .map_err(|e| {
        if exact {
            "the exact-key ingest run failed".into()
        } else {
            e.to_string()
        }
    })?;
    watch.log(&format!("run ended {:?}", report.state));
    Ok(report.state)
}

/// How often the monitor prints a line of progress.
const PROGRESS_EVERY: Duration = Duration::from_secs(60);

/// The runner's own thread beside the engine (docs/plans/ingest-stall.md): a line of progress
/// every minute on stdout, and the stall watchdog. When nothing has been read, sent or recorded
/// for [`watch::STALL_MS`], it writes the run's terminal `failed` status itself and ends the
/// process with exit code 1: a thread stuck inside the engine would otherwise keep the run
/// `running`, idle, until its deadline.
fn monitor(watch: &Watch, dest: &dyn Dest, run: &str, finished: &AtomicBool, exact: bool) {
    let mut last_line = std::time::Instant::now();
    while !finished.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_secs(1));
        let now = SystemClock.now_ms();
        if last_line.elapsed() >= PROGRESS_EVERY {
            last_line = std::time::Instant::now();
            println!("ingest runner: {}", watch.progress_line(now));
        }
        if finished.load(Ordering::SeqCst) {
            return;
        }
        if let Some(why) = watch.stalled(now, watch::STALL_MS) {
            match watch.fail_stalled(dest, run, now, &why) {
                Ok(_) => eprintln!("ingest runner: {why}; the run is failed"),
                Err(_) if exact => {
                    eprintln!("ingest runner: {why}; its failed status was not written")
                }
                Err(e) => eprintln!("ingest runner: {why}; its failed status was not written: {e}"),
            }
            std::process::exit(1);
        }
    }
}
