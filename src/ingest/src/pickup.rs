//! The failed-only pick-up (docs/plans/ingest-retry.md): which source keys of a chain of runs
//! are still failed, read from their manifest parts (a report lists at most 200 failures).

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::decide::Verdict;

/// Most keys a failed-only pick-up takes in one run: its job carries them. A larger set is
/// taken in turns: plan again, continuing the pick-up, for the rest.
pub const MAX_KEYS: usize = 2_000;

/// The source keys still failed across a chain of runs, fed oldest run first.
#[derive(Debug, Default)]
pub struct Failed {
    /// Key to its listed size, for the estimate.
    failed: BTreeMap<String, u64>,
    /// This run's keys with a failed line, and with a line of another verdict.
    run_failed: BTreeMap<String, u64>,
    run_ok: BTreeSet<String>,
}

#[derive(Deserialize)]
struct LineOrigin {
    key: String,
    #[serde(default)]
    listed_size: u64,
}

#[derive(Deserialize)]
struct Line {
    origin: LineOrigin,
    verdict: Option<Verdict>,
}

impl Failed {
    pub fn new() -> Self {
        Self::default()
    }

    /// One manifest part of the run being fed. A line that cannot be read is skipped.
    pub fn part(&mut self, text: &str) {
        for raw in text.lines() {
            // Most lines are neither failed nor about a key failed so far: skip them unparsed.
            if self.failed.is_empty() && !raw.contains("\"failed\"") {
                continue;
            }
            let Ok(line) = serde_json::from_str::<Line>(raw) else {
                continue;
            };
            // A failed member fails its archive's key: the pick-up reads the archive again.
            if line.verdict == Some(Verdict::Failed) {
                self.run_failed
                    .insert(line.origin.key, line.origin.listed_size);
            } else if self.failed.contains_key(&line.origin.key) {
                self.run_ok.insert(line.origin.key);
            }
        }
    }

    /// Ends the run being fed: a key it took without a failure is no longer failed, a key it
    /// failed is.
    pub fn end_run(&mut self) {
        for key in std::mem::take(&mut self.run_ok) {
            if !self.run_failed.contains_key(&key) {
                self.failed.remove(&key);
            }
        }
        self.failed.append(&mut self.run_failed);
    }

    /// The keys still failed, sorted, with their listed sizes.
    pub fn keys(&self) -> &BTreeMap<String, u64> {
        &self.failed
    }
}

/// The keys and bytes a pick-up of `failed` takes: the first [`MAX_KEYS`] in key order.
pub fn chosen(failed: &BTreeMap<String, u64>) -> (Vec<String>, u64) {
    let keys: Vec<String> = failed.keys().take(MAX_KEYS).cloned().collect();
    let bytes = failed
        .values()
        .take(MAX_KEYS)
        .fold(0u64, |a, b| a.saturating_add(*b));
    (keys, bytes)
}
