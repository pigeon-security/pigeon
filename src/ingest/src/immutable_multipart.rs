//! Bounded, server-side checkpoints for a create-only R2 blob upload.
use serde::{Deserialize, Serialize};

use crate::{backup_digest::BackupDigest, datastore};

pub const PART_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_BYTES: u64 = 10_000 * PART_BYTES;

#[derive(Debug, PartialEq, Eq)]
pub enum PartAction {
    Upload,
    Replay,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reconciliation {
    Ours,
    AlreadyPresent,
    Unresolved,
}

/// The atomic completion is the only write that publishes an object. An existing object's
/// metadata is proof of our own write only if it carries this upload's unique write ID.
pub fn reconcile(
    expected: &Write,
    observed: Option<(u64, Option<&str>, Option<&str>)>,
) -> Reconciliation {
    match observed {
        Some((size, Some(digest), Some(id)))
            if size == expected.size && digest == expected.sha256 && id == expected.write_id =>
        {
            Reconciliation::Ours
        }
        Some(_) => Reconciliation::AlreadyPresent,
        None => Reconciliation::Unresolved,
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub size: u64,
    pub sha256: String,
    pub write_id: String,
    /// A disposable canary under [`CANARY_PREFIX`] rather than a content-addressed blob
    /// (docs/plans/multipart-enable.md, "Canary").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub canary: bool,
}

impl Write {
    pub fn new(key: &str, size: u64, write_id: String) -> Option<Self> {
        let sha256 = key.rsplit('/').next()?;
        if !(PART_BYTES + 1..=MAX_BYTES).contains(&size)
            || !digest_ok(sha256)
            || key != crate::blob_key(sha256)
            || !digest_ok(&write_id)
        {
            return None;
        }
        Some(Self {
            size,
            sha256: sha256.into(),
            write_id,
            canary: false,
        })
    }

    /// The Data Worker's own canary write: [`CANARY_BYTES`] at [`canary_key`], never a blob.
    pub fn canary(sha256: &str, write_id: String) -> Option<Self> {
        if !digest_ok(sha256) || !digest_ok(&write_id) {
            return None;
        }
        Some(Self {
            size: CANARY_BYTES,
            sha256: sha256.into(),
            write_id,
            canary: true,
        })
    }

    pub fn key(&self) -> String {
        if self.canary {
            canary_key(&self.sha256)
        } else {
            crate::blob_key(&self.sha256)
        }
    }
}

/// Where the Data Worker's multipart canary writes, and keeps its last result. Nothing under it
/// is a blob: the backup skips it, and only the canary deletes there.
pub const CANARY_PREFIX: &str = "ingest/canary/";
/// The canary's size: three parts, of 16, 16 and 8 MiB.
pub const CANARY_BYTES: u64 = 2 * PART_BYTES + PART_BYTES / 2;
/// The stored result of the last canary.
pub const CANARY_RESULT: &str = "ingest/canary/multipart-result.json";

pub fn canary_key(sha256: &str) -> String {
    format!("{CANARY_PREFIX}multipart/{sha256}")
}

/// Whether `key` is one the canary may write or delete: a digest directly under its prefix.
pub fn is_canary_key(key: &str) -> bool {
    key.strip_prefix(CANARY_PREFIX)
        .and_then(|rest| rest.strip_prefix("multipart/"))
        .is_some_and(digest_ok)
}

/// Part `number` (1-based) of the canary seeded by `nonce`: the nonce first, so each canary's
/// digest (and key) is its own, then a cheap fixed pattern. `None` past the last part.
pub fn canary_part(nonce: &[u8], number: u32) -> Option<Vec<u8>> {
    let offset = u64::from(number.checked_sub(1)?) * PART_BYTES;
    let remaining = CANARY_BYTES.checked_sub(offset).filter(|r| *r > 0)?;
    let len = remaining.min(PART_BYTES) as usize;
    // A fixed pattern of period 251, laid down a cycle at a time.
    let cycle: Vec<u8> = (0..251usize).map(|i| (i * 31 % 251) as u8).collect();
    let mut bytes = Vec::with_capacity(len + 251);
    let first = offset as usize % 251;
    bytes.extend_from_slice(&cycle[first..]);
    while bytes.len() < len {
        bytes.extend_from_slice(&cycle);
    }
    bytes.truncate(len);
    if number == 1 {
        let n = nonce.len().min(len);
        bytes[..n].copy_from_slice(&nonce[..n]);
    }
    Some(bytes)
}

/// The SHA-256 hex of the whole canary seeded by `nonce`.
pub fn canary_sha256(nonce: &[u8]) -> String {
    let mut digest = BackupDigest::default();
    let mut number = 1;
    let mut last = Vec::new();
    while let Some(part) = canary_part(nonce, number) {
        if !last.is_empty() {
            let _ = digest.update(&last);
        }
        last = part;
        number += 1;
    }
    digest.finish(&last).unwrap_or_default()
}

fn digest_ok(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Deserialize, Serialize)]
struct Part {
    sha256: String,
    etag: String,
}

/// A part pinned or uploaded ahead of the verified prefix (docs/plans/ingest-head-of-line.md,
/// slice b): its bytes' digest, the SHA-256 state its sender says comes before it, and the state
/// after it computed here from its bytes (none for the last part, whose bytes finish the
/// object's SHA-256 from that state).
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ahead {
    sha256: String,
    prefix: BackupDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<BackupDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
}

/// Most parts pinned ahead of the verified prefix, so the checkpoint row stays small.
pub const AHEAD: u32 = 16;
/// Parts of one upload a sender may have in flight at once, as `multipart-start` answers it.
pub const PARALLEL: u32 = 4;
/// The header that carries a part's prefix state ([`BackupDigest::state_hex`]).
pub const PREFIX_HEADER: &str = "x-ingest-prefix";

/// What part `number`'s bytes prove, worked out once per request ([`Checkpoint::prove`]): its
/// digest and, when known, the state before it and the state after it.
#[derive(Debug, Clone)]
pub struct Proof {
    number: u32,
    sha256: String,
    chain: Option<(BackupDigest, Option<BackupDigest>)>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub write: Write,
    /// The SHA-256 state after `parts`, the verified prefix.
    digest: BackupDigest,
    parts: Vec<Part>,
    /// A pin of the next part from an older Worker (one part at a time).
    pending: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty",
        with = "ahead_keys"
    )]
    ahead: std::collections::BTreeMap<u32, Ahead>,
}

/// `ahead` is a JSON object keyed by part number. JSON keys are strings, and serde cannot turn
/// them back into numbers when the checkpoint is read inside an internally tagged enum (the
/// Data Worker's `Saved`, tagged by `state`): it buffers the object first and then refuses the
/// string keys. So the keys are written and read as strings here, the same JSON as before.
mod ahead_keys {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Ahead;

    pub fn serialize<S: Serializer>(
        ahead: &BTreeMap<u32, Ahead>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ahead
            .iter()
            .map(|(number, part)| (number.to_string(), part))
            .collect::<BTreeMap<String, &Ahead>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<u32, Ahead>, D::Error> {
        BTreeMap::<String, Ahead>::deserialize(deserializer)?
            .into_iter()
            .map(|(number, part)| {
                number
                    .parse::<u32>()
                    .map(|n| (n, part))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

impl Checkpoint {
    pub fn new(write: Write) -> Self {
        Self {
            write,
            digest: BackupDigest::default(),
            parts: Vec::new(),
            pending: None,
            ahead: Default::default(),
        }
    }

    pub fn part_bytes(&self, number: u32) -> Option<u64> {
        let offset = u64::from(number.checked_sub(1)?) * PART_BYTES;
        let remaining = self.write.size.checked_sub(offset)?;
        (remaining > 0).then_some(remaining.min(PART_BYTES))
    }

    /// Works out what part `number` with `bytes` proves, from `prefix` (the state its sender
    /// says comes before it) or, for the next part in order, the verified state. The state after
    /// it is computed from the bytes; the last part must finish the object's SHA-256. None when
    /// the bytes cannot be that part of this object. Costs a pass over the bytes, so a request
    /// does it once and keeps the proof across checkpoint reloads.
    pub fn prove(&self, number: u32, bytes: &[u8], prefix: Option<BackupDigest>) -> Option<Proof> {
        if self.part_bytes(number)? != bytes.len() as u64 {
            return None;
        }
        let index = number as usize - 1;
        let sha256 = datastore::sha256_hex(bytes);
        let prefix = match prefix {
            Some(p) => Some(p),
            None if index == self.parts.len() => Some(self.digest.clone()),
            None => None,
        };
        let chain = match prefix {
            Some(prefix) => {
                if prefix.bytes() != u64::from(number - 1) * PART_BYTES {
                    return None;
                }
                let after = if self.part_bytes(number + 1).is_some() {
                    let mut after = prefix.clone();
                    after.update(bytes)?;
                    Some(after)
                } else {
                    if prefix.clone().finish(bytes).as_deref() != Some(self.write.sha256.as_str()) {
                        return None;
                    }
                    None
                };
                Some((prefix, after))
            }
            None => None,
        };
        Some(Proof {
            number,
            sha256,
            chain,
        })
    }

    /// Persist this pin before the provider request. A delayed or retried request can then only
    /// upload the same bytes for a part number, even if its Worker lease has expired.
    pub fn pin_proof(&mut self, proof: &Proof) -> Option<PartAction> {
        let number = proof.number;
        let index = number as usize - 1;
        if let Some(part) = self.parts.get(index) {
            return (part.sha256 == proof.sha256).then_some(PartAction::Replay);
        }
        if let Some(a) = self.ahead.get(&number) {
            if a.sha256 != proof.sha256 || proof.chain.as_ref().is_some_and(|(p, _)| *p != a.prefix)
            {
                return None;
            }
            return Some(if a.etag.is_some() {
                PartAction::Replay
            } else {
                PartAction::Upload
            });
        }
        if index == self.parts.len()
            && let Some(pinned) = &self.pending
        {
            if *pinned != proof.sha256 {
                return None;
            }
            self.pending = None;
        }
        let (prefix, after) = proof.chain.clone()?;
        // The next part must follow the verified prefix; a later one is checked when the
        // prefix reaches it.
        if (index == self.parts.len() && prefix != self.digest)
            || number as usize > self.parts.len() + AHEAD as usize
        {
            return None;
        }
        self.ahead.insert(
            number,
            Ahead {
                sha256: proof.sha256.clone(),
                prefix,
                after,
                etag: None,
            },
        );
        Some(PartAction::Upload)
    }

    /// Records R2's receipt for a pinned part, then advances the verified prefix over every
    /// uploaded part whose stated prefix is the verified state before it.
    pub fn confirm_proof(&mut self, proof: &Proof, etag: &str) -> Option<()> {
        let etag = etag.trim_matches('"');
        if !valid_etag(etag) {
            return None;
        }
        match self.pin_proof(proof)? {
            PartAction::Replay if (proof.number as usize) <= self.parts.len() => return Some(()),
            _ => {}
        }
        self.ahead.get_mut(&proof.number)?.etag = Some(etag.to_string());
        while let Some(next) = self.ahead.get(&(self.parts.len() as u32 + 1)) {
            if next.etag.is_none() || next.prefix != self.digest {
                break;
            }
            let next = self.ahead.remove(&(self.parts.len() as u32 + 1))?;
            if let Some(after) = next.after {
                self.digest = after;
            }
            self.parts.push(Part {
                sha256: next.sha256,
                etag: next.etag?,
            });
        }
        Some(())
    }

    /// [`Checkpoint::pin_proof`] for the next part in order, as one part at a time sends it.
    pub fn pin(&mut self, number: u32, bytes: &[u8]) -> Option<PartAction> {
        let proof = self.prove(number, bytes, None)?;
        self.pin_proof(&proof)
    }

    /// [`Checkpoint::confirm_proof`] for the next part in order.
    pub fn confirm(&mut self, number: u32, bytes: &[u8], etag: &str) -> Option<()> {
        let proof = self.prove(number, bytes, None)?;
        self.confirm_proof(&proof, etag)
    }

    /// Only fully verified part lists can be encoded for create-only completion.
    pub fn completion_xml(&self) -> Option<String> {
        if self.pending.is_some()
            || !self.ahead.is_empty()
            || self.parts.len() as u64 != self.write.size.div_ceil(PART_BYTES)
        {
            return None;
        }
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (i, part) in self.parts.iter().enumerate() {
            if !valid_etag(&part.etag) {
                return None;
            }
            let number = i + 1;
            let etag = &part.etag;
            xml.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>\"{etag}\"</ETag></Part>"
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        Some(xml)
    }
}

fn valid_etag(etag: &str) -> bool {
    etag.len() == 32 && etag.bytes().all(|c| c.is_ascii_hexdigit())
}

/// CompleteMultipartUpload evaluates this condition atomically at commit. A conditional
/// initiation alone never provides create-only publication.
pub const CREATE_ONLY: (&str, &str) = ("if-none-match", "*");

/// The headers of the create-only completion besides those SigV4 adds (`host`, `x-amz-date`,
/// `x-amz-content-sha256`, `authorization`). It is signed with the bucket-scoped parent key
/// itself, so it carries no `x-amz-security-token` (multipart-enable.md, "Completion signing").
pub fn completion_headers() -> Vec<(String, String)> {
    vec![
        (CREATE_ONLY.0.into(), CREATE_ONLY.1.into()),
        ("content-type".into(), "application/xml".into()),
    ]
}

/// R2's answer to a create-only `CompleteMultipartUpload`.
#[derive(Debug, PartialEq, Eq)]
pub enum Completion {
    /// A 2xx with no `<Error>` body. Publication is still confirmed only by the object's metadata.
    Completed,
    /// 404 `NoSuchUpload`: this upload ID can never publish.
    NoSuchUpload,
    /// 412 `PreconditionFailed`: the key exists, and R2 aborted this upload.
    PreconditionFailed,
    /// Any other answer, with R2's error `<Code>` (empty when there is none). The upload may
    /// still be open.
    Failed { status: u16, code: String },
}

impl Completion {
    /// R2's answer to a completion with HTTP `status` and `body`. S3 may answer an error inside
    /// a 200, so a body's `<Error>` counts whatever the status.
    pub fn of(status: u16, body: &str) -> Self {
        let code = error_code(body);
        if !body.contains("<Error>") && (200..300).contains(&status) {
            return Self::Completed;
        }
        match (status, code.as_str()) {
            (404, "NoSuchUpload") => Self::NoSuchUpload,
            (412, "PreconditionFailed") => Self::PreconditionFailed,
            _ => Self::Failed { status, code },
        }
    }

    /// The upload ID can no longer publish (and so may be closed).
    pub fn definitive(&self) -> bool {
        matches!(self, Self::NoSuchUpload | Self::PreconditionFailed)
    }

    /// R2 refused the request itself: a 4xx other than the definitive answers, a conflict
    /// (409, which leaves the upload open) or a throttle (429). Retrying the same request
    /// cannot help until the cause is fixed.
    pub fn refused(&self) -> bool {
        matches!(self, Self::Failed { status, .. }
            if (400..500).contains(status) && !matches!(status, 409 | 429))
    }

    /// `"<status> <Code>"`, for a reply or a canary detail. Only the status and R2's bounded
    /// error code, never a credential, upload ID or message text.
    pub fn detail(&self) -> String {
        match self {
            Self::Completed => "2xx".into(),
            Self::NoSuchUpload => "404 NoSuchUpload".into(),
            Self::PreconditionFailed => "412 PreconditionFailed".into(),
            Self::Failed { status, code } if code.is_empty() => status.to_string(),
            Self::Failed { status, code } => format!("{status} {code}"),
        }
    }
}

/// The first `<Code>` of an S3 error body: ASCII letters and digits only, at most 64.
fn error_code(body: &str) -> String {
    let Some((_, rest)) = body.split_once("<Code>") else {
        return String::new();
    };
    let code = rest.split_once("</Code>").map_or("", |(code, _)| code);
    if code.len() > 64 || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return String::new();
    }
    code.to_string()
}

/// Most multipart parts one runner uploads at once, over all its files: each is a 16 MiB
/// request the Data Worker holds in memory while it writes it.
pub const MAX_PARTS_IN_FLIGHT: u64 = 16;

/// Parts in flight of one sender, now and at most, bounded by a limit across all its files.
#[derive(Debug)]
pub struct PartGauge {
    now: std::sync::Mutex<u64>,
    freed: std::sync::Condvar,
    limit: u64,
    max: std::sync::atomic::AtomicU64,
}

impl Default for PartGauge {
    fn default() -> Self {
        Self::new(MAX_PARTS_IN_FLIGHT)
    }
}

impl PartGauge {
    /// A gauge allowing `limit` parts in flight at once (at least one).
    pub fn new(limit: u64) -> Self {
        Self {
            now: std::sync::Mutex::new(0),
            freed: std::sync::Condvar::new(),
            limit: limit.max(1),
            max: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The most parts in flight at once so far.
    pub fn max(&self) -> u64 {
        self.max.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Waits for room, then counts one more part in flight.
    fn up(&self) {
        let Ok(mut now) = self.now.lock() else {
            return;
        };
        while *now >= self.limit {
            now = match self.freed.wait(now) {
                Ok(n) => n,
                Err(_) => return,
            };
        }
        *now += 1;
        self.max
            .fetch_max(*now, std::sync::atomic::Ordering::Relaxed);
    }

    fn down(&self) {
        if let Ok(mut now) = self.now.lock() {
            *now = now.saturating_sub(1);
        }
        self.freed.notify_one();
    }
}

/// Sends one part: its number, its prefix state when sent concurrently, and its bytes.
pub type SendPart<'a> = dyn Fn(u32, Option<&str>, &[u8]) -> Result<(), crate::Error> + Sync + 'a;

/// Reads the `size` bytes of `body` in parts of [`PART_BYTES`], in order, and sends each with
/// `send(number, prefix, bytes)`: one at a time with no prefix when `parallel` is 1 (a Worker
/// that takes parts only in order), else up to `parallel` at once, each with the SHA-256 state
/// before it ([`BackupDigest::state_hex`]) so the Worker can verify the chain
/// (docs/plans/ingest-head-of-line.md, slice b). At most `parallel + 1` parts are held in
/// memory. The first failure stops sending and is answered.
pub fn send_parts(
    body: &mut dyn std::io::Read,
    size: u64,
    parallel: usize,
    gauge: &PartGauge,
    send: &SendPart<'_>,
) -> Result<(), crate::Error> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, mpsc};

    let unreadable = |e: std::io::Error| {
        crate::Error::Dest(format!(
            "could not read a managed multipart payload: {}",
            crate::managed_destination::safe_detail(&e.to_string())
        ))
    };
    let count = u32::try_from(size.div_ceil(PART_BYTES))
        .map_err(|_| crate::Error::Dest("payload is outside managed multipart limits".into()))?;
    let length = |number: u32| (size - u64::from(number - 1) * PART_BYTES).min(PART_BYTES) as usize;
    // A part whose sending panics fails the file, never the gauge or the threads waiting on it
    // (docs/plans/ingest-stall.md).
    let send_one = |number: u32, prefix: Option<&str>, part: &[u8]| {
        gauge.up();
        let sent =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| send(number, prefix, part)))
                .unwrap_or_else(|_| {
                    Err(crate::Error::Dest(format!(
                        "sending multipart part {number} stopped unexpectedly"
                    )))
                });
        gauge.down();
        sent
    };
    if parallel <= 1 {
        let mut bytes = vec![0; PART_BYTES.min(size) as usize];
        for number in 1..=count {
            let part = &mut bytes[..length(number)];
            body.read_exact(part).map_err(unreadable)?;
            send_one(number, None, part)?;
        }
        return Ok(());
    }
    let failed: Mutex<Option<crate::Error>> = Mutex::new(None);
    let stop = AtomicBool::new(false);
    let (tx, rx) = mpsc::sync_channel::<(u32, String, Vec<u8>)>(0);
    let rx = Mutex::new(rx);
    let read = std::thread::scope(|scope| {
        for _ in 0..parallel {
            scope.spawn(|| {
                loop {
                    let job = match rx.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => return,
                    };
                    let Ok((number, prefix, bytes)) = job else {
                        return;
                    };
                    if stop.load(Ordering::SeqCst) {
                        continue;
                    }
                    if let Err(e) = send_one(number, Some(&prefix), &bytes) {
                        stop.store(true, Ordering::SeqCst);
                        if let Ok(mut first) = failed.lock() {
                            first.get_or_insert(e);
                        }
                    }
                }
            });
        }
        let tx = tx;
        let mut state = BackupDigest::default();
        for number in 1..=count {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let mut bytes = vec![0; length(number)];
            if let Err(e) = body.read_exact(&mut bytes) {
                stop.store(true, Ordering::SeqCst);
                return Err(unreadable(e));
            }
            let prefix = state.state_hex();
            if number < count && state.update(&bytes).is_none() {
                stop.store(true, Ordering::SeqCst);
                return Err(unreadable(std::io::Error::other(
                    "the part state overflowed",
                )));
            }
            if tx.send((number, prefix, bytes)).is_err() {
                break;
            }
        }
        Ok(())
    });
    if let Some(e) = failed.into_inner().ok().flatten() {
        return Err(e);
    }
    read
}

/// A multipart slot as the Data Worker keeps it, one D1 row per run and blob. Every change is a
/// compare-and-swap on the row's encoded text.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Saved {
    /// An initiation in flight since `since_ms`. A row from before the lease has none and is
    /// reclaimable at once ([`STARTING_LEASE_MS`]).
    Starting {
        write: Write,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_ms: Option<u64>,
    },
    Open {
        id: String,
        checkpoint: Checkpoint,
    },
    Published {
        write: Write,
    },
    Closed {
        write: Write,
    },
}

impl Saved {
    pub fn write(&self) -> &Write {
        match self {
            Self::Starting { write, .. } | Self::Published { write } | Self::Closed { write } => {
                write
            }
            Self::Open { checkpoint, .. } => &checkpoint.write,
        }
    }

    /// The row's text, the value every compare-and-swap compares.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// How long an initiation may hold its slot in [`Saved::Starting`] before another
/// `multipart-start` of the same run and blob reclaims it (docs/plans/ingest-fast-small.md,
/// slice 1). An initiation is a D1 insert, the budget charge and R2's upload creation: seconds
/// even under load, so a row older than this is one whose request died or timed out.
pub const STARTING_LEASE_MS: u64 = 30_000;

/// Waits before a runner sends `multipart-start` again after the Worker answered that another
/// initiation of the same slot is in flight: about 50 s in all, past [`STARTING_LEASE_MS`], so
/// the last try finds the slot open or reclaimable.
pub const STARTING_PAUSES_MS: [u64; 5] = [1_000, 3_000, 8_000, 15_000, 25_000];

/// Whether a `multipart-start` refusal (status and body) means another initiation of the same
/// slot is in flight or was just superseded: the same request soon gets an answer.
pub fn initiation_pending(status: u16, body: &[u8]) -> bool {
    status == 409
        && serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| {
            matches!(
                v["state"].as_str(),
                Some(
                    "upload initiation unresolved"
                        | "another initiation is in progress"
                        | "multipart initiation checkpoint changed"
                )
            )
        })
}

/// What a `multipart-start` answers ([`start`]); the Data Worker maps each to its reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Started {
    /// The slot's upload is open (made now or earlier).
    Open,
    /// The slot's object is published, by this run.
    Published,
    /// The slot holds a different size or key.
    Different,
    /// The slot's upload was closed without publishing.
    Closed,
    /// The destination already holds an object this request cannot prove is ours.
    Exists,
    /// Another initiation of the slot is in flight, within its lease: ask again soon.
    InProgress,
    /// The run's write budget refused the size.
    Budget,
    /// The slot changed while this initiation ran (it was reclaimed): ask again.
    Superseded,
}

impl Started {
    /// The HTTP status and `state` the Data Worker answers.
    pub fn reply(&self) -> (u16, &'static str) {
        match self {
            Self::Open => (200, "open"),
            Self::Published => (200, "published"),
            Self::Different => (409, "different upload already reserved"),
            Self::Closed => (409, "upload closed"),
            Self::Exists => (412, "destination already exists"),
            Self::InProgress => (409, "upload initiation unresolved"),
            Self::Budget => (429, "upload exceeds the admitted run budget"),
            Self::Superseded => (409, "multipart initiation checkpoint changed"),
        }
    }
}

/// The storage a `multipart-start` works on: the slot's row (compare-and-swap on its text) and
/// the bucket. The Data Worker implements it over D1 and the R2 binding, the smoke suite in
/// memory. Single-threaded (WASM), so the futures need not be `Send`.
#[allow(async_fn_in_trait)]
pub trait Slot {
    type Error;
    /// The row's text and state, if any.
    async fn load(&self) -> Result<Option<(String, Saved)>, Self::Error>;
    /// Inserts the row only if there is none; whether it did.
    async fn insert(&self, body: &str) -> Result<bool, Self::Error>;
    /// Replaces the row only if its text is still `previous`; whether it did.
    async fn replace(&self, previous: &str, next: &str) -> Result<bool, Self::Error>;
    /// Removes the row only if its text is still `previous`.
    async fn remove(&self, previous: &str) -> Result<(), Self::Error>;
    /// What the bucket holds at the write's key ([`reconcile`]).
    async fn head(&self, write: &Write) -> Result<Reconciliation, Self::Error>;
    /// Creates an R2 multipart upload for the write (with its `sha256` and `write-id`
    /// metadata) and answers its ID.
    async fn create(&self, write: &Write) -> Result<String, Self::Error>;
    /// Aborts upload `id` of the write's key.
    async fn abort(&self, write: &Write, id: &str) -> Result<(), Self::Error>;
}

/// Times [`start`] reads the slot again after losing a race to reclaim it.
const START_TRIES: u32 = 3;

/// One `multipart-start` of `write` at `now_ms`. A slot left [`Saved::Starting`] by an earlier
/// request that died (a timeout, a Worker error, a retry of the same start) is reclaimed once
/// older than [`STARTING_LEASE_MS`]: if the bucket holds the object it is answered as before,
/// otherwise the row is taken over by compare-and-swap and the upload made again, so of two
/// concurrent starts exactly one initiates; the other answers [`Started::InProgress`] (or the
/// upload, once open). An upload the dead request may have made has no ID anyone holds, so it
/// can never be completed (only a completion publishes); R2 expires it. `reserve` charges the
/// run's budget once per initiation, a reclaimed one included (failed writes are charged too).
pub async fn start<S, F, R>(
    slot: &S,
    write: Write,
    now_ms: u64,
    reserve: F,
) -> Result<Started, S::Error>
where
    S: Slot,
    F: FnOnce(u64) -> R,
    R: std::future::Future<Output = Result<bool, S::Error>>,
{
    let (size, key) = (write.size, write.key());
    for _ in 0..START_TRIES {
        let prior = match slot.load().await? {
            Some((raw, old)) => {
                if old.write().size != size || old.write().key() != key {
                    return Ok(Started::Different);
                }
                let (old_write, since_ms) = match old {
                    Saved::Open { .. } => return Ok(Started::Open),
                    Saved::Published { .. } => return Ok(Started::Published),
                    Saved::Closed { .. } => return Ok(Started::Closed),
                    Saved::Starting { write, since_ms } => (write, since_ms),
                };
                if since_ms.is_some_and(|t| now_ms < t.saturating_add(STARTING_LEASE_MS)) {
                    return Ok(Started::InProgress);
                }
                // Stale. The earlier initiation's write identity is kept, so its object, had
                // it somehow been published, is still recognised as ours.
                match slot.head(&old_write).await? {
                    Reconciliation::Ours => {
                        let next = Saved::Published { write: old_write }.encode();
                        slot.replace(&raw, &next).await?;
                        return Ok(Started::Published);
                    }
                    Reconciliation::AlreadyPresent => {
                        let next = Saved::Closed { write: old_write }.encode();
                        slot.replace(&raw, &next).await?;
                        return Ok(Started::Exists);
                    }
                    Reconciliation::Unresolved => {}
                }
                let next = Saved::Starting {
                    write: old_write,
                    since_ms: Some(now_ms),
                }
                .encode();
                if !slot.replace(&raw, &next).await? {
                    continue;
                }
                next
            }
            None => {
                if slot.head(&write).await? != Reconciliation::Unresolved {
                    // This request did not independently verify the existing object's bytes.
                    return Ok(Started::Exists);
                }
                let next = Saved::Starting {
                    write,
                    since_ms: Some(now_ms),
                }
                .encode();
                if !slot.insert(&next).await? {
                    // Another start inserted first: answer what it left.
                    return match slot.load().await? {
                        Some((_, Saved::Open { .. })) => Ok(Started::Open),
                        _ => Ok(Started::InProgress),
                    };
                }
                next
            }
        };
        return initiate(slot, prior, reserve).await;
    }
    Ok(Started::InProgress)
}

/// The initiation of the slot whose row is now `prior`, a fresh [`Saved::Starting`].
async fn initiate<S, F, R>(slot: &S, prior: String, reserve: F) -> Result<Started, S::Error>
where
    S: Slot,
    F: FnOnce(u64) -> R,
    R: std::future::Future<Output = Result<bool, S::Error>>,
{
    let Ok(Saved::Starting { write, .. }) = serde_json::from_str::<Saved>(&prior) else {
        return Ok(Started::Superseded);
    };
    match reserve(write.size).await {
        Ok(true) => {}
        Ok(false) => {
            slot.remove(&prior).await?;
            return Ok(Started::Budget);
        }
        Err(e) => {
            let _ = slot.remove(&prior).await;
            return Err(e);
        }
    }
    let id = match slot.create(&write).await {
        Ok(id) => id,
        Err(e) => {
            // Nothing was made, or nothing anyone holds: free the slot for the retry now.
            let _ = slot.remove(&prior).await;
            return Err(e);
        }
    };
    let open = Saved::Open {
        id,
        checkpoint: Checkpoint::new(write),
    };
    let replaced = slot.replace(&prior, &open.encode()).await;
    let Saved::Open { id, checkpoint } = open else {
        unreachable!("built as open above")
    };
    match replaced {
        Ok(true) => Ok(Started::Open),
        Ok(false) => {
            // Reclaimed meanwhile: the reclaimer's upload is the slot's; cancel ours.
            slot.abort(&checkpoint.write, &id).await?;
            Ok(Started::Superseded)
        }
        Err(e) => {
            let _ = slot.abort(&checkpoint.write, &id).await;
            Err(e)
        }
    }
}
