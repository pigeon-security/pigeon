//! Source reads tried again after a throttling or transient answer.
//!
//! An object store under load answers some GETs with HTTP 503 ("slow down"), sometimes in waves
//! of hundreds (a DigitalOcean Spaces run of 51,000 files counted 4,297 failed this way). A read
//! is idempotent and, until its response headers arrive, has given its consumer nothing, so it
//! is safe to send again. [`Retrier::run`] does that for an attempt that failed before its body:
//!
//! - **What is tried again**: HTTP 503 and 429, and S3's `SlowDown` (throttling); 500, 502 and
//!   504; and a connection that failed or broke before the response (transient). Anything else
//!   (a 403, a 404, a wrong range) fails at once, as before.
//! - **How long**: at most [`Policy::attempts`] tries, waiting an exponential backoff with
//!   jitter between them (or the answer's `Retry-After`, when longer), each wait at most
//!   [`Policy::max_pause_ms`], and no more than [`Policy::budget_ms`] waited in all. Then the
//!   read fails with its last error, noting the tries.
//! - **Every try is new**: the caller's attempt signs or fetches its URL again, so a presigned
//!   URL that expired during the wait is replaced (the signing queue keeps a URL only while it
//!   is fresh).
//! - **Shared pause**: a throttling answer also holds every thread's next request for a short
//!   while ([`Policy::shared_pause_ms`] at most), so a burst of 503s eases the pressure on the
//!   provider rather than meeting a wall of immediate retries. Without throttling nothing waits.
//! - **Once per file**: the engine tries a failed read again itself; a key whose retries were
//!   spent in the last few minutes gets one try, not another full round of waits.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pigeon_ingest::Error;
use pigeon_ingest::timing::SourceRetries;

/// How an attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Not worth trying again: fails the read at once.
    Fatal,
    /// A transient server or connection failure.
    Transient,
    /// The provider asked to slow down.
    Throttled,
}

/// A failed attempt: its error, whether to try again, and the answer's `Retry-After`.
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    pub verdict: Verdict,
    pub retry_after_ms: Option<u64>,
}

impl Failure {
    pub fn fatal(error: Error) -> Self {
        Self {
            error,
            verdict: Verdict::Fatal,
            retry_after_ms: None,
        }
    }
}

/// The verdict on an HTTP error status, given the start of its body (an S3 error document).
pub fn status_verdict(code: u16, body: &str) -> Verdict {
    match code {
        429 | 503 => Verdict::Throttled,
        _ if body.contains("SlowDown") => Verdict::Throttled,
        500 | 502 | 504 => Verdict::Transient,
        _ => Verdict::Fatal,
    }
}

/// The verdict on a Data Worker's error status (a source signing or a managed-destination
/// write): 429 and 503 (a busy run budget, Cloudflare's 1102) are throttling; every other 5xx
/// but 501 is transient; any other status (a 403, a 409) fails at once.
pub fn worker_verdict(code: u16) -> Verdict {
    match code {
        429 | 503 => Verdict::Throttled,
        501 => Verdict::Fatal,
        500..=599 => Verdict::Transient,
        _ => Verdict::Fatal,
    }
}

/// The verdict on a connection-level failure: a request that never got its response.
pub fn transport_verdict(kind: ureq::ErrorKind) -> Verdict {
    use ureq::ErrorKind::*;
    match kind {
        Dns | ConnectionFailed | Io | BadStatus => Verdict::Transient,
        _ => Verdict::Fatal,
    }
}

/// A `Retry-After` header's wait: whole seconds only (an HTTP date is ignored).
pub fn retry_after_ms(value: Option<&str>) -> Option<u64> {
    let seconds: u64 = value?.trim().parse().ok()?;
    Some(seconds.saturating_mul(1000))
}

/// The limits of [`Retrier::run`].
#[derive(Debug, Clone)]
pub struct Policy {
    /// Tries in all, the first included.
    pub attempts: u32,
    /// The first backoff; each next one doubles.
    pub base_ms: u64,
    /// The longest single wait, `Retry-After` included.
    pub max_pause_ms: u64,
    /// The most a read waits in all before it fails.
    pub budget_ms: u64,
    /// The longest a throttling answer holds every thread's next request.
    pub shared_pause_ms: u64,
    /// How long a key whose retries were spent gets one try only.
    pub spent_for_ms: u64,
}

impl Default for Policy {
    /// Six tries, waits of about 1, 2, 4, 8 and 16 seconds (half to all of each, at random),
    /// none over 20 seconds, a minute in all; a throttling answer pauses all threads up to 2
    /// seconds.
    fn default() -> Self {
        Self {
            attempts: 6,
            base_ms: 1_000,
            max_pause_ms: 20_000,
            budget_ms: 60_000,
            shared_pause_ms: 2_000,
            spent_for_ms: 5 * 60_000,
        }
    }
}

/// The time a retrier waits in: the wall clock in the runner, a fake one in tests.
pub trait Sleeper: Send + Sync {
    /// Milliseconds on a monotonic clock.
    fn now_ms(&self) -> u64;
    fn sleep(&self, ms: u64);
}

/// The real clock.
pub struct SystemSleeper(Instant);

impl Default for SystemSleeper {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Sleeper for SystemSleeper {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
    fn sleep(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// Keys whose retries were spent, kept at most this many.
const SPENT_MAX: usize = 4096;
/// At most one log line about throttling this often.
const LOG_EVERY_MS: u64 = 10_000;

/// Tries a source read again per its [`Policy`]; shared by all of a source's threads.
pub struct Retrier {
    policy: Policy,
    sleeper: Box<dyn Sleeper>,
    /// No thread sends a request before this time (a throttling answer's shared pause).
    paused_until: AtomicU64,
    spent: Mutex<HashMap<String, u64>>,
    jitter: AtomicU64,
    last_log: AtomicU64,
    retries: AtomicU64,
    throttled: AtomicU64,
    wait_ms: AtomicU64,
    gave_up: AtomicU64,
    /// What it retries, for its log line: `source` reads or `destination` writes.
    what: &'static str,
}

impl Default for Retrier {
    fn default() -> Self {
        Self::new(Policy::default(), Box::new(SystemSleeper::default()))
    }
}

impl Retrier {
    pub fn new(policy: Policy, sleeper: Box<dyn Sleeper>) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x9e37_79b9, |d| d.as_nanos() as u64);
        Self {
            policy,
            sleeper,
            paused_until: AtomicU64::new(0),
            spent: Mutex::new(HashMap::new()),
            jitter: AtomicU64::new(seed),
            last_log: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            throttled: AtomicU64::new(0),
            wait_ms: AtomicU64::new(0),
            gave_up: AtomicU64::new(0),
            what: "source",
        }
    }

    /// The same retrier, logging its throttling as `what`'s (`destination`).
    pub fn named(mut self, what: &'static str) -> Self {
        self.what = what;
        self
    }

    /// What it has counted so far.
    pub fn stats(&self) -> SourceRetries {
        SourceRetries {
            retries: self.retries.load(Ordering::Relaxed),
            throttled: self.throttled.load(Ordering::Relaxed),
            wait_ms: self.wait_ms.load(Ordering::Relaxed),
            gave_up: self.gave_up.load(Ordering::Relaxed),
        }
    }

    /// A number in `0..=n` (splitmix64 over a shared counter: spread, not secret).
    fn random(&self, n: u64) -> u64 {
        let mut z = self
            .jitter
            .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        if n == u64::MAX { z } else { z % (n + 1) }
    }

    /// The wait before try `tried + 1`: half to all of `base × 2^(tried-1)`, or the answer's
    /// `Retry-After` when longer, at most `max_pause_ms`.
    fn delay(&self, tried: u32, retry_after_ms: Option<u64>) -> u64 {
        let step = self
            .policy
            .base_ms
            .saturating_mul(1u64 << (tried.saturating_sub(1)).min(20))
            .min(self.policy.max_pause_ms);
        let jittered = step / 2 + self.random(step - step / 2);
        jittered
            .max(retry_after_ms.unwrap_or(0))
            .min(self.policy.max_pause_ms)
    }

    /// Waits out a shared pause, if one holds.
    fn wait_shared_pause(&self) {
        let until = self.paused_until.load(Ordering::Relaxed);
        let now = self.sleeper.now_ms();
        if until > now {
            let ms = (until - now).min(self.policy.shared_pause_ms);
            self.wait_ms.fetch_add(ms, Ordering::Relaxed);
            self.sleeper.sleep(ms);
        }
    }

    fn spent_recently(&self, key: &str, now: u64) -> bool {
        self.spent
            .lock()
            .ok()
            .and_then(|spent| spent.get(key).copied())
            .is_some_and(|at| now < at.saturating_add(self.policy.spent_for_ms))
    }

    fn note_spent(&self, key: &str, now: u64) {
        if let Ok(mut spent) = self.spent.lock() {
            if spent.len() >= SPENT_MAX {
                let keep = self.policy.spent_for_ms;
                spent.retain(|_, at| now < at.saturating_add(keep));
                if spent.len() >= SPENT_MAX {
                    spent.clear();
                }
            }
            spent.insert(key.to_owned(), now);
        }
    }

    fn log_throttled(&self, now: u64, why: &Error, wait: u64) {
        let last = self.last_log.load(Ordering::Relaxed);
        if (last == 0 || now >= last.saturating_add(LOG_EVERY_MS))
            && self
                .last_log
                .compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let s = self.stats();
            println!(
                "ingest runner: the {what} is throttling ({why}); {what} requests pause about \
                 {wait} ms and are tried again ({} retries, {} gave up so far)",
                s.retries,
                s.gave_up,
                what = self.what
            );
        }
    }

    /// Runs `attempt` for the object `key` (none for a listing) until it succeeds, fails for
    /// good, or its tries or wait are spent. Each call of `attempt` must be a whole new request
    /// that has handed nothing to the caller yet.
    pub fn run<T>(
        &self,
        key: Option<&str>,
        mut attempt: impl FnMut() -> Result<T, Failure>,
    ) -> Result<T, Error> {
        let started = self.sleeper.now_ms();
        let one_try = key.is_some_and(|key| self.spent_recently(key, started));
        let mut tried = 0u32;
        let mut waited = 0u64;
        loop {
            self.wait_shared_pause();
            tried += 1;
            let failure = match attempt() {
                Ok(value) => return Ok(value),
                Err(failure) => failure,
            };
            if failure.verdict == Verdict::Fatal {
                return Err(failure.error);
            }
            if one_try {
                return Err(annotate(
                    failure.error,
                    "; not tried again: this file's retries were spent",
                ));
            }
            let wait = self.delay(tried, failure.retry_after_ms);
            if tried >= self.policy.attempts || waited.saturating_add(wait) > self.policy.budget_ms
            {
                let now = self.sleeper.now_ms();
                if let Some(key) = key {
                    self.note_spent(key, now);
                }
                self.gave_up.fetch_add(1, Ordering::Relaxed);
                let secs = now.saturating_sub(started).div_ceil(1000);
                return Err(annotate(
                    failure.error,
                    &format!(" (after {tried} tries over {secs} s)"),
                ));
            }
            let now = self.sleeper.now_ms();
            if failure.verdict == Verdict::Throttled {
                self.throttled.fetch_add(1, Ordering::Relaxed);
                let until = now.saturating_add(wait.min(self.policy.shared_pause_ms));
                self.paused_until.fetch_max(until, Ordering::Relaxed);
                self.log_throttled(now, &failure.error, wait);
            }
            self.retries.fetch_add(1, Ordering::Relaxed);
            self.wait_ms.fetch_add(wait, Ordering::Relaxed);
            waited += wait;
            self.sleeper.sleep(wait);
        }
    }
}

/// `error` with `note` after its text (a source error keeps its words, so logs still match).
fn annotate(error: Error, note: &str) -> Error {
    match error {
        Error::Source(text) => Error::Source(format!("{text}{note}")),
        other => other,
    }
}
