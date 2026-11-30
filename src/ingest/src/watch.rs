//! A run's live progress, its last log lines and the stall watchdog
//! (docs/plans/ingest-stall.md).
//!
//! The engine counts bytes and recorded objects here as they move, and writes every
//! `status.json` through [`Watch::write_status`]. The runner reads it from its own thread: a line
//! of progress now and then, and, when nothing has moved for [`STALL_MS`], [`Watch::fail_stalled`]
//! writes a terminal `failed` status in the engine's place, since a thread stuck inside the
//! engine keeps the engine from ever returning.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use crate::Error;
use crate::engine::Dest;
use crate::manifest::{Activity, Report, RunState, Status, report_key, status_key};

/// How long a run may go with no byte read or sent and no object recorded before the watchdog
/// fails it. A hash-only read of a giant file and a long multipart upload both move bytes.
pub const STALL_MS: i64 = 15 * 60_000;
/// Log lines kept for a failed status.
pub const LOG_LINES: usize = 20;
/// Most characters of one log line.
pub const LOG_CHARS: usize = 240;

/// What the engine last wrote, and whether the watchdog has ended the run in its place.
#[derive(Default)]
struct Shown {
    last: Option<Status>,
    ended: bool,
}

/// One run's progress, shared by the engine's threads and the runner's watchdog.
pub struct Watch {
    read: AtomicU64,
    sent: AtomicU64,
    extracted: AtomicU64,
    in_flight: AtomicU64,
    large: AtomicU64,
    backlog: AtomicU64,
    progress_ms: AtomicI64,
    shown: Mutex<Shown>,
    log: Mutex<VecDeque<String>>,
    /// Log lines also go to stdout (the runner; not the smoke suite).
    echo: bool,
}

impl Watch {
    /// A watch whose last progress is `now_ms`; `echo` prints each log line to stdout.
    pub fn new(now_ms: i64, echo: bool) -> Self {
        Self {
            read: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            extracted: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            large: AtomicU64::new(0),
            backlog: AtomicU64::new(0),
            progress_ms: AtomicI64::new(now_ms),
            shown: Mutex::new(Shown::default()),
            log: Mutex::new(VecDeque::new()),
            echo,
        }
    }

    /// Something moved at `now_ms`.
    pub fn moved(&self, now_ms: i64) {
        self.progress_ms.fetch_max(now_ms, Ordering::Relaxed);
    }

    /// `n` bytes read from the source.
    pub fn read(&self, n: u64, now_ms: i64) {
        self.read.fetch_add(n, Ordering::Relaxed);
        self.moved(now_ms);
    }

    /// `n` bytes handed to an upload.
    pub fn sent(&self, n: u64, now_ms: i64) {
        self.sent.fetch_add(n, Ordering::Relaxed);
        self.moved(now_ms);
    }

    /// `n` bytes of an archive member inflated into the spool: a walk extracting a large member
    /// reads no source byte, and is not stalled.
    pub fn extracted(&self, n: u64, now_ms: i64) {
        self.extracted.fetch_add(n, Ordering::Relaxed);
        self.moved(now_ms);
    }

    /// Objects in flight, large ones in flight and the backlog, as the coordinator sees them.
    pub fn flight(&self, in_flight: usize, large: usize, backlog: usize) {
        self.in_flight.store(in_flight as u64, Ordering::Relaxed);
        self.large.store(large as u64, Ordering::Relaxed);
        self.backlog.store(backlog as u64, Ordering::Relaxed);
    }

    /// The live progress now.
    pub fn activity(&self) -> Activity {
        Activity {
            bytes_read: self.read.load(Ordering::Relaxed),
            bytes_sent: self.sent.load(Ordering::Relaxed),
            bytes_extracted: self.extracted.load(Ordering::Relaxed),
            in_flight: self.in_flight.load(Ordering::Relaxed),
            large_in_flight: self.large.load(Ordering::Relaxed),
            backlog: self.backlog.load(Ordering::Relaxed),
            progress_ms: self.progress_ms.load(Ordering::Relaxed),
        }
    }

    /// Keeps `line` (cut to [`LOG_CHARS`], control characters dropped) among the last
    /// [`LOG_LINES`], and prints it when echoing. Callers never put an object name in it.
    pub fn log(&self, line: &str) {
        let line: String = line
            .chars()
            .filter(|c| !c.is_control())
            .take(LOG_CHARS)
            .collect();
        if self.echo {
            println!("ingest runner: {line}");
        }
        if let Ok(mut log) = self.log.lock() {
            if log.len() >= LOG_LINES {
                log.pop_front();
            }
            log.push_back(line);
        }
    }

    /// The last log lines, oldest first.
    pub fn tail(&self) -> Vec<String> {
        self.log
            .lock()
            .map(|log| log.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Writes `status` with `write` (answers whether it was stored), unless the watchdog has
    /// already ended the run; keeps it as the last status. One write at a time, so the
    /// watchdog's terminal status and the engine's never interleave.
    pub fn write_status(&self, status: Status, write: impl FnOnce(&Status) -> bool) -> bool {
        let Ok(mut shown) = self.shown.lock() else {
            return false;
        };
        if shown.ended {
            return false;
        }
        let stored = write(&status);
        shown.last = Some(status);
        stored
    }

    /// The last status the engine wrote.
    pub fn last_status(&self) -> Option<Status> {
        self.shown.lock().ok().and_then(|s| s.last.clone())
    }

    /// Why the run counts as stalled at `now_ms` after `stall_ms` with nothing moving, if it
    /// does. A run whose last status is terminal is not stalled.
    pub fn stalled(&self, now_ms: i64, stall_ms: i64) -> Option<String> {
        let a = self.activity();
        let idle = now_ms.saturating_sub(a.progress_ms);
        if idle < stall_ms {
            return None;
        }
        let terminal = self.last_status().is_some_and(|s| {
            matches!(
                s.state,
                RunState::Done | RunState::Failed | RunState::Stopped
            )
        });
        if terminal {
            return None;
        }
        Some(format!(
            "stalled: nothing read, sent or recorded for {} min ({} objects in flight, {} large, {} waiting to be recorded)",
            idle / 60_000,
            a.in_flight,
            a.large_in_flight,
            a.backlog
        ))
    }

    /// Ends a stalled run in the engine's place: writes a `failed` status (the last one's
    /// counters, `why` as its error, the live progress and the log tail) to `dest`, and keeps
    /// the engine from writing another; then a `failed` report with the same counters, so the
    /// run's audit reads real counts. The checkpoint is left as the engine last wrote it, valid
    /// for a continuation. Answers the status written. The caller then exits.
    pub fn fail_stalled(
        &self,
        dest: &dyn Dest,
        run: &str,
        now_ms: i64,
        why: &str,
    ) -> Result<Status, Error> {
        self.log(why);
        let mut shown = self
            .shown
            .lock()
            .map_err(|_| Error::Io("the run's status is unavailable".into()))?;
        shown.ended = true;
        let mut status = shown.last.clone().unwrap_or_else(|| Status {
            run: run.to_string(),
            state: RunState::Running,
            dry_run: false,
            counters: Default::default(),
            started_ms: now_ms,
            updated_ms: now_ms,
            read_rate: 0.0,
            eta_s: None,
            last_error: None,
            timings: None,
            activity: None,
            log: Vec::new(),
        });
        status.state = RunState::Failed;
        status.updated_ms = now_ms;
        status.last_error = Some(why.to_string());
        status.activity = Some(self.activity());
        status.log = self.tail();
        let body = serde_json::to_vec(&status).map_err(|e| Error::Io(e.to_string()))?;
        dest.put_object(&status_key(run), &body, "application/json")?;
        shown.last = Some(status.clone());
        let report = Report::failed_from(&status, now_ms, why);
        let written = serde_json::to_vec(&report)
            .map_err(|e| Error::Io(e.to_string()))
            .and_then(|body| dest.put_object(&report_key(run), &body, "application/json"));
        if let Err(e) = written {
            self.log(&format!("the failed report was not written: {e}"));
        }
        Ok(status)
    }

    /// One line of progress for the log: the last status's counters and the live activity.
    pub fn progress_line(&self, now_ms: i64) -> String {
        let a = self.activity();
        let (files, failed, state) = self
            .last_status()
            .map(|s| (s.counters.files, s.counters.failed, s.state))
            .unwrap_or((0, 0, RunState::Starting));
        format!(
            "{state:?}: {files} files recorded, {failed} failed; {} MB read, {} MB sent; {} in flight ({} large), {} waiting; last progress {} s ago",
            a.bytes_read / 1_000_000,
            a.bytes_sent / 1_000_000,
            a.in_flight,
            a.large_in_flight,
            a.backlog,
            now_ms.saturating_sub(a.progress_ms) / 1000
        )
    }
}
