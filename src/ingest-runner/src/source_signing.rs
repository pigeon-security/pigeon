//! Reserve a bounded number of disjoint source signing batches across the runner's threads.

use std::collections::{BTreeSet, HashMap};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pigeon_ingest::{
    Error, source_credentials as wire,
    timing::{Stage, Stages},
};

/// The control Worker and Secrets Store see at most this many concurrent signing requests.
pub const PARALLEL: usize = 8;
const CACHE: usize = 4096;
const FRESH: Duration = Duration::from_secs(40);
const EXPIRY_MARGIN: u64 = 2;

pub enum Signed {
    Urls(Vec<String>),
    /// The older Data Worker rejected get_many. Subsequent signing uses its single-key route.
    Unsupported,
}

struct Cached {
    url: String,
    until: Instant,
}

impl Cached {
    fn new(url: String, started: Instant) -> Result<Self, Error> {
        // The Data Worker may shorten the normal lifetime near the run grant's deadline.
        // Measure from before the RPC, not from response arrival.
        let seconds = url
            .split_once('?')
            .and_then(|(_, query)| {
                query
                    .split('&')
                    .find_map(|field| field.strip_prefix("X-Amz-Expires=")?.parse::<u64>().ok())
            })
            .filter(|&seconds| {
                seconds > EXPIRY_MARGIN && seconds <= u64::from(wire::GET_MAX_SECONDS)
            })
            .ok_or_else(|| {
                Error::Source("missing or exhausted signed source URL lifetime".into())
            })?;
        let until = started + FRESH.min(Duration::from_secs(seconds - EXPIRY_MARGIN));
        if Instant::now() >= until {
            return Err(Error::Source(
                "the source URL expired before signing completed".into(),
            ));
        }
        Ok(Self { url, until })
    }
}

struct State {
    upcoming: BTreeSet<String>,
    signed: HashMap<String, Cached>,
    in_flight: BTreeSet<String>,
    active: usize,
    batches: bool,
}

pub struct SigningQueue {
    limit: usize,
    state: Mutex<State>,
    changed: Condvar,
    stages: Arc<Stages>,
}

fn elapsed_us(start: Instant) -> u64 {
    start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

// A JSON string needs quotes and a separator, and escapes the literal quote and
// backslash. Control characters are rejected separately by the wire contract.
fn key_json_bytes(key: &str) -> usize {
    key.len()
        + key
            .bytes()
            .filter(|&byte| matches!(byte, b'"' | b'\\'))
            .count()
        + 3
}

impl SigningQueue {
    pub fn new(parallel: usize) -> Self {
        Self {
            limit: parallel.clamp(1, PARALLEL),
            state: Mutex::new(State {
                upcoming: BTreeSet::new(),
                signed: HashMap::new(),
                in_flight: BTreeSet::new(),
                active: 0,
                batches: true,
            }),
            changed: Condvar::new(),
            stages: Arc::new(Stages::new()),
        }
    }

    pub fn listed<'a>(&self, keys: impl IntoIterator<Item = &'a str>) {
        if let Ok(mut state) = self.state.lock() {
            for key in keys {
                if !state.batches || state.upcoming.len() >= CACHE {
                    break;
                }
                if !state.in_flight.contains(key) && !state.signed.contains_key(key) {
                    state.upcoming.insert(key.to_owned());
                }
            }
        }
    }

    pub fn stages(&self) -> &Arc<Stages> {
        &self.stages
    }

    pub fn url(
        &self,
        key: &str,
        sign: impl Fn(&[String], bool) -> Result<Signed, Error>,
    ) -> Result<String, Error> {
        let start = Instant::now();
        let result = self.acquire(key, &sign);
        self.stages
            .add(Stage::SourceUrlAcquire, elapsed_us(start), 0);
        result
    }

    fn acquire(
        &self,
        key: &str,
        sign: &impl Fn(&[String], bool) -> Result<Signed, Error>,
    ) -> Result<String, Error> {
        let unavailable = || Error::Source("the source signing queue is unavailable".into());
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let mut waited = None;
        loop {
            if let Some(url) = state
                .signed
                .get(key)
                .filter(|url| Instant::now() < url.until)
            {
                self.stages.add(Stage::SourceUrlCacheHit, 0, 0);
                if let Some(at) = waited {
                    self.stages.add(Stage::SourceSignerWait, elapsed_us(at), 0);
                }
                return Ok(url.url.clone());
            }
            state.signed.remove(key);
            if state.active < self.limit && !state.in_flight.contains(key) {
                break;
            }
            waited.get_or_insert_with(Instant::now);
            state = self.changed.wait(state).map_err(|_| unavailable())?;
        }
        if let Some(at) = waited {
            self.stages.add(Stage::SourceSignerWait, elapsed_us(at), 0);
        }
        let mut keys = vec![key.to_owned()];
        if state.batches {
            let mut bytes = key.len();
            let mut request_bytes = key_json_bytes(key) + 64;
            keys.extend(
                state
                    .upcoming
                    .range::<str, _>((Excluded(key), Unbounded))
                    // A key the Data Worker refuses would sink the whole batch.
                    .filter(|next| wire::read_key_refusal(next).is_none())
                    .take_while(|next| {
                        bytes += next.len();
                        request_bytes += key_json_bytes(next);
                        bytes <= wire::GET_MANY_KEY_BYTES && request_bytes <= wire::REQUEST_MAX
                    })
                    .take(wire::GET_MANY - 1)
                    .cloned(),
            );
        }
        for key in &keys {
            state.upcoming.remove(key);
            state.in_flight.insert(key.clone());
        }
        let batching =
            state.batches && wire::valid_batch(&keys) && wire::read_key_refusal(key).is_none();
        state.active += 1;
        drop(state);
        // Gives the slot and the keys back if signing panics, so the threads waiting on them
        // are not left waiting forever (docs/plans/ingest-stall.md).
        let mut held = Held {
            queue: self,
            keys: &keys,
            done: false,
        };

        let mut unsupported = false;
        let batch = if batching {
            let started = Instant::now();
            let result = sign(&keys, true);
            self.stages
                .add(Stage::SourceSigningRpc, elapsed_us(started), 0);
            match result {
                Ok(Signed::Urls(urls)) if urls.len() == keys.len() => urls
                    .into_iter()
                    .map(|url| Cached::new(url, started))
                    .collect::<Result<Vec<_>, _>>()
                    .ok(),
                Ok(Signed::Unsupported) => {
                    unsupported = true;
                    None
                }
                _ => None,
            }
        } else {
            None
        };
        let urls = match batch {
            Some(urls) => Ok(urls),
            None => {
                let started = Instant::now();
                let result = sign(&keys[..1], false);
                self.stages
                    .add(Stage::SourceSigningRpc, elapsed_us(started), 0);
                match result {
                    Ok(Signed::Urls(mut result)) if result.len() == 1 => {
                        Cached::new(result.remove(0), started).map(|url| vec![url])
                    }
                    Ok(_) => Err(Error::Source("invalid Data Worker source download".into())),
                    Err(error) => Err(error),
                }
            }
        };

        held.done = true;
        drop(held);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cached = urls.as_ref().map_or(0, Vec::len);
        if unsupported {
            state.batches = false;
            state.upcoming.clear();
        }
        for (i, key) in keys.iter().enumerate() {
            state.in_flight.remove(key);
            if i >= cached && state.batches && state.upcoming.len() < CACHE {
                state.upcoming.insert(key.clone());
            }
        }
        state.active -= 1;
        let result = urls.and_then(|urls| {
            if Instant::now() >= urls[0].until {
                return Err(Error::Source(
                    "the source URL expired in the signing queue".into(),
                ));
            }
            let wanted = urls[0].url.clone();
            insert(
                &mut state.signed,
                keys.into_iter().take(urls.len()).zip(urls),
            );
            Ok(wanted)
        });
        self.changed.notify_all();
        result
    }
}

/// A signing slot and its keys in flight, given back on drop unless the request finished.
struct Held<'q> {
    queue: &'q SigningQueue,
    keys: &'q [String],
    done: bool,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        for key in self.keys {
            state.in_flight.remove(key);
        }
        state.active = state.active.saturating_sub(1);
        drop(state);
        self.queue.changed.notify_all();
    }
}

fn insert(
    signed: &mut HashMap<String, Cached>,
    items: impl ExactSizeIterator<Item = (String, Cached)>,
) {
    if signed.len() + items.len() > CACHE {
        let now = Instant::now();
        signed.retain(|_, url| now < url.until);
        let remove = (signed.len() + items.len()).saturating_sub(CACHE);
        let stale: Vec<_> = signed.keys().take(remove).cloned().collect();
        for key in stale {
            signed.remove(&key);
        }
    }
    signed.extend(items);
}
