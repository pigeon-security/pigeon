//! The decision for one file: left behind only when R2 certainly holds the same bytes
//! (decision 13.1), otherwise copied.

use serde::{Deserialize, Serialize};

use crate::metrics::Metrics;

/// What a `HEAD` on the blob's key answered, when the object exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    /// Its `content-length`.
    pub size: u64,
    /// Its `x-amz-meta-sha256`, if any.
    pub sha256: Option<String>,
    /// Its `x-amz-meta-blake3`, if any.
    pub blake3: Option<String>,
}

impl Head {
    /// An attested match. Compare BLAKE3 too when both sides carry it.
    pub fn matches_bytes(&self, size: u64, sha256: &str, blake3: Option<&str>) -> bool {
        self.size == size
            && self
                .sha256
                .as_deref()
                .is_some_and(|sha| sha.eq_ignore_ascii_case(sha256))
            && self
                .blake3
                .as_deref()
                .zip(blake3)
                .is_none_or(|(held, incoming)| held.eq_ignore_ascii_case(incoming))
    }
}

/// What is known about the blob's key before deciding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// This run already stored or confirmed this SHA-256.
    SeenInRun,
    /// R2 has no object at the key.
    Absent,
    /// R2 has an object at the key.
    Present(Head),
}

/// What happens to the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Copied to its blob key.
    Upload,
    /// Would be copied, in a dry run.
    WouldUpload,
    /// Left behind: R2 certainly holds the same bytes.
    Duplicate,
    /// R2 holds something else at the key: copied aside to `quarantine/`, reported.
    Conflict,
    /// Reading or hashing failed after retries.
    Failed,
    /// Not read, with a flag saying why (an encrypted member, a limit).
    Skipped,
    /// Not read: the index holds a stored sighting of the same source key with the same ETag
    /// and size, whose blob R2 holds (docs/plans/ingest-retry.md).
    Unchanged,
    /// An archive container opened completely in a run that does not keep archives
    /// (`keep_archives` false): every member was stored or already held, so its own bytes were
    /// not written (decision 13.2). Its members' lines name it as their `parent_sha256`; its
    /// line has no `r2_key`.
    NotKept,
}

/// Why, in one word, for the manifest and the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Rule 1: seen earlier in this run.
    SeenInRun,
    /// Rule 2: equal size and SHA-256 (and BLAKE3 when both have it) on the R2 object.
    InR2,
    /// Rule 3: the R2 object differs in size or a hash.
    Mismatch,
    /// Rule 4: the R2 object carries no SHA-256 to compare.
    Unattested,
    /// Rule 5: nothing at the key.
    New,
    /// The read failed.
    Error,
    /// Not opened, for a flag's reason.
    Flagged,
    /// The same key, ETag and size as an indexed sighting of a stored blob.
    SameSource,
    /// Opened completely and every member stored or already held (`not_kept`).
    Extracted,
}

/// One decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub verdict: Verdict,
    pub reason: Reason,
}

/// Decides for a file with `metrics` given `lookup` (rules 1 to 5 of decision 13.1):
///
/// 1. `SeenInRun` is `Duplicate` (`SeenInRun`).
/// 2. `Present` with equal size, equal SHA-256 metadata (hex, any case) and, when both sides
///    have a BLAKE3, equal BLAKE3 is `Duplicate` (`InR2`).
/// 3. `Present` with any other difference is `Conflict` (`Mismatch`).
/// 4. `Present` with no SHA-256 metadata is `Upload` (`Unattested`).
/// 5. `Absent` is `Upload` (`New`).
///
/// Nothing else ever produces `Duplicate`. In a dry run every `Upload` is `WouldUpload` (the
/// reason is kept) and a `Conflict` stays `Conflict` (nothing is written).
pub fn decide(metrics: &Metrics, lookup: &Lookup, dry_run: bool) -> Decision {
    let (verdict, reason) = match lookup {
        Lookup::SeenInRun => (Verdict::Duplicate, Reason::SeenInRun),
        Lookup::Absent => (Verdict::Upload, Reason::New),
        Lookup::Present(head) => match &head.sha256 {
            None => (Verdict::Upload, Reason::Unattested),
            Some(_) => {
                if head.matches_bytes(metrics.size, &metrics.sha256, Some(&metrics.blake3)) {
                    (Verdict::Duplicate, Reason::InR2)
                } else {
                    (Verdict::Conflict, Reason::Mismatch)
                }
            }
        },
    };
    let verdict = if dry_run && verdict == Verdict::Upload {
        Verdict::WouldUpload
    } else {
        verdict
    };
    Decision { verdict, reason }
}
