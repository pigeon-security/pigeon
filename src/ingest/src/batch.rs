//! Small payload writes sent together (docs/plans/ingest-fast-small.md, slice 2c).
//!
//! Each worker thread hands its small write to a [`Batcher`] and waits for its own answer. At
//! most `senders` requests are in flight; a thread whose write is still queued sends the next
//! batch (the oldest queued writes, its own or not) when one is free. So nothing waits for a
//! timer: a lone write goes at once, and while requests are slow the queue fills and the next
//! request carries more. Each write gets its own result, so a failed one is tried again alone by
//! the engine's retry, never with the writes that succeeded.

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};

use crate::Error;

/// One small payload write: what `put-blob` sends.
#[derive(Clone, Debug)]
pub struct Small {
    pub key: String,
    pub sha256: String,
    pub blake3: String,
    pub bytes: Vec<u8>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<(u64, Small)>,
    done: HashMap<u64, Result<(), Error>>,
    sending: usize,
    next: u64,
}

/// Sends one batch and answers one result per write, in order.
pub type SendBatch<'a> = dyn Fn(&[Small]) -> Vec<Result<(), Error>> + Sync + 'a;

pub struct Batcher {
    state: Mutex<State>,
    changed: Condvar,
    senders: usize,
    items: usize,
    bytes: u64,
}

impl Batcher {
    /// At most `senders` batches in flight, each at most `items` writes and `bytes` bytes (a
    /// single write larger than that still goes, alone).
    pub fn new(senders: usize, items: usize, bytes: u64) -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            senders: senders.max(1),
            items: items.max(1),
            bytes,
        }
    }

    /// Writes queued and not yet sent.
    pub fn queued(&self) -> usize {
        self.state.lock().map(|s| s.queue.len()).unwrap_or_default()
    }

    /// Queues `item` and answers its result once a batch carrying it has been sent by `send`,
    /// which answers one result per write, in order.
    pub fn put(&self, item: Small, send: &SendBatch) -> Result<(), Error> {
        let lost = || Error::Io("the batched write was lost".into());
        let mut state = self.state.lock().map_err(|_| lost())?;
        let id = state.next;
        state.next += 1;
        state.queue.push_back((id, item));
        self.changed.notify_all();
        loop {
            if let Some(result) = state.done.remove(&id) {
                return result;
            }
            if state.sending < self.senders && !state.queue.is_empty() {
                let mut ids = Vec::new();
                let mut batch = Vec::new();
                let mut bytes = 0_u64;
                while let Some((_, next)) = state.queue.front() {
                    let size = next.bytes.len() as u64;
                    if batch.len() == self.items || (!batch.is_empty() && bytes + size > self.bytes)
                    {
                        break;
                    }
                    let (queued, next) = state.queue.pop_front().ok_or_else(lost)?;
                    bytes += size;
                    ids.push(queued);
                    batch.push(next);
                }
                state.sending += 1;
                drop(state);
                let results =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| send(&batch)))
                        .ok()
                        .filter(|r| r.len() == batch.len())
                        .unwrap_or_else(|| {
                            vec![Err(Error::Dest("a batched write failed".into())); batch.len()]
                        });
                state = self.state.lock().map_err(|_| lost())?;
                state.sending -= 1;
                state.done.extend(ids.into_iter().zip(results));
                self.changed.notify_all();
                continue;
            }
            state = self.changed.wait(state).map_err(|_| lost())?;
        }
    }
}
