//! Dehydrating a Data store (docs/plans/data-dehydrate.md): proving that its B2 backup holds
//! every R2 object, byte for byte and under an active lock, before its R2 bucket goes. Pure:
//! the Data Worker reads R2 and B2, core reads the report, and both decide with these.
//!
//! - **Freeze.** While the record's `data.dehydrate` is `frozen` (or `verified`), the Data
//!   Worker refuses every write path ([`refuses_while_frozen`]) and answers mail with a
//!   temporary failure ([`mail_answer`]), so senders retry and nothing bounces.
//! - **Verify.** A bounded, resumable check job on the backup queue: one page of R2 objects per
//!   delivery ([`PAGE`]), each [`classify`]d against its B2 copy's `HEAD`, the bucket checked
//!   once per run ([`BucketChecks`]). Each page writes one manifest part to B2 and a summary of
//!   counts to the Jobs audit; the last writes the manifest's `index.json` and the [`Report`].
//! - **Privacy.** The manifest names objects and lives only in the tenant's own B2 bucket. The
//!   page summaries, the progress and the report hold counts, times and digests, never a name.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backup_digest::BackupDigest;
use crate::datastore::{self, sha256_hex};

/// The shortest retention a verified copy must still have, in days, unless the run asks for
/// more (the owner's decision 3: 30). The Worker's key cannot extend a lock, so once
/// retain-until passes, a B2 copy is protected only by the key's scope and the B2 account.
pub const MIN_RETENTION_DAYS: u32 = 30;

/// R2 objects checked in one delivery: each costs a B2 `HEAD`, and an object whose SHA-256
/// neither its key nor its checksum gives is hashed, so a page stays well inside a Worker
/// invocation's subrequests and time.
pub const PAGE: u32 = 48;

/// The largest object hashed inline when neither its key nor its R2 checksum gives its SHA-256:
/// the copy path's single-request bound. A larger one is hashed on its own queue messages
/// ([`LargeHashing`]), up to [`LARGE_HASH_MAX_BYTES`].
pub const HASH_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The largest object a verify hashes at all, on its own queue messages: the backup copy
/// path's own bound (10,000 multipart parts of 16 MiB, 156.25 GiB), so every object the backup
/// can copy can be checked. A larger one has no B2 copy to find, and stays `unreadable`
/// (`too_large_unhashed`).
pub const LARGE_HASH_MAX_BYTES: u64 = 10_000 * HASH_MAX_BYTES;

/// The bytes of a large object hashed in one delivery: one ranged R2 read, streamed through
/// SHA-256 and never buffered whole, well inside a Worker invocation's default CPU limit. A
/// whole number of SHA-256 blocks, so the digest checkpoints between deliveries.
pub const LARGE_HASH_STEP_BYTES: u64 = 8 * HASH_MAX_BYTES;

/// The most manifest parts one run writes: the page counter's width (`part-NNNNN`), 4.8
/// million objects.
pub const MAX_PAGES: u32 = 100_000;

/// What the Data Worker answers a write while the store is frozen.
pub const FROZEN: &str = "frozen: this Data store is frozen for dehydration; writes are refused \
                          until it is unfrozen (data.dehydrate removed)";

/// What the Data Worker answers a read once the R2 bucket is gone.
pub const DEHYDRATED: &str = "dehydrated: restore from B2";

/// The SMTP answer for mail while frozen: a temporary failure (4xx), so senders retry.
pub const MAIL_TEMPORARY: &str = "451 4.3.2 this mailbox is temporarily not accepting mail; \
                                  please retry later";

/// The record's `data.dehydrate.state`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Writes are refused; the backup may be verified.
    Frozen,
    /// A verify run found every object `ok`; the R2 bucket may be deleted.
    Verified,
    /// The R2 bucket is deleted; the B2 backup and its manifest are what remains.
    Dehydrated,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::Verified => "verified",
            Self::Dehydrated => "dehydrated",
        }
    }

    /// Whether the Data Worker refuses writes in this state: every state does.
    pub fn refuses_writes(self) -> bool {
        true
    }
}

/// How the Data Worker is bound for a dehydrate state: `frozen` (writes refused, reads served)
/// for `frozen` and `verified`, `dehydrated` (no `DATA` binding) once the bucket is gone.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Binding {
    Frozen,
    Dehydrated,
}

impl Binding {
    pub fn of(state: State) -> Self {
        match state {
            State::Frozen | State::Verified => Self::Frozen,
            State::Dehydrated => Self::Dehydrated,
        }
    }

    /// The text binding's value, `DEHYDRATE`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::Dehydrated => "dehydrated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "frozen" => Some(Self::Frozen),
            "dehydrated" => Some(Self::Dehydrated),
            _ => None,
        }
    }
}

/// The Data Worker's text binding naming its [`Binding`].
pub const BINDING: &str = "DEHYDRATE";

/// Whether the Data Worker refuses `path` while frozen: every route that writes R2 or starts
/// work that would (ingest runs and their brokers, the managed destination and its multipart
/// publishing, mail import, archive deletion). Reads, status and stop keep working.
pub fn refuses_while_frozen(path: &str) -> bool {
    matches!(
        path,
        crate::protocol::START_PATH
            | crate::managed_destination::PATH
            | crate::managed_destination::CANARY_PATH
            | crate::archive_delete::PATH
            | crate::mail_backfill::PATH
            | crate::scaleway::BROKER_PATH
            | "/data/mail-import"
            | "/data/mail-import/staged"
            | "/data/mail-import/terminal"
            | "/ingest/digitalocean/compute"
            | crate::browse_run::BACKFILL_PATH
    )
}

/// How the Data Worker answers mail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailAnswer {
    /// Store it as usual.
    Accept,
    /// A temporary failure (SMTP 4xx): the sender keeps the message and retries. Never a
    /// rejection, which bounces.
    TemporaryFailure(&'static str),
}

impl MailAnswer {
    /// The SMTP reply class: 4 for a temporary failure, 2 when accepted.
    pub fn smtp_class(self) -> u8 {
        match self {
            Self::Accept => 2,
            Self::TemporaryFailure(_) => 4,
        }
    }
}

/// Mail's answer while the store is `frozen` (owner's decision 4: answer 4xx so senders
/// retry), else accepted.
pub fn mail_answer(binding: Option<Binding>) -> MailAnswer {
    match binding {
        None => MailAnswer::Accept,
        Some(_) => MailAnswer::TemporaryFailure(MAIL_TEMPORARY),
    }
}

/// One object's outcome in a verify run.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// B2 holds it: the same length, SHA-256 and R2 key, under a long enough lock.
    Ok,
    /// B2 has no object at its name.
    Missing,
    /// B2's object differs in length, SHA-256 or R2 key.
    Mismatch,
    /// B2's object is not locked, or its retain-until is sooner than the minimum.
    LockShort,
    /// The R2 object or its B2 copy could not be read, or its SHA-256 could not be found: why
    /// is an [`UnreadableReason`] ([`PageResults::add_unreadable`]).
    Unreadable,
}

/// Why an object is `unreadable`. Fixed reasons only: never a key, bucket name or URL.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreadableReason {
    /// Larger than [`LARGE_HASH_MAX_BYTES`], with its SHA-256 in neither its key nor its R2
    /// checksum: its B2 name cannot be known.
    TooLargeUnhashed,
    /// Reading the R2 object (its `HEAD`, or its bytes to hash them) failed, or it changed or
    /// went while it was read.
    R2ReadFailed,
    /// The `HEAD` of its B2 copy failed (not a 404, which is `missing`).
    B2HeadFailed,
}

/// `unreadable` objects per [`UnreadableReason`]. Their sum is `unreadable`, except in reports
/// written before the reasons were counted, which have none.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UnreadableByReason {
    pub too_large_unhashed: u64,
    pub r2_read_failed: u64,
    pub b2_head_failed: u64,
}

impl UnreadableByReason {
    pub fn add(&mut self, reason: UnreadableReason) {
        match reason {
            UnreadableReason::TooLargeUnhashed => self.too_large_unhashed += 1,
            UnreadableReason::R2ReadFailed => self.r2_read_failed += 1,
            UnreadableReason::B2HeadFailed => self.b2_head_failed += 1,
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.too_large_unhashed += other.too_large_unhashed;
        self.r2_read_failed += other.r2_read_failed;
        self.b2_head_failed += other.b2_head_failed;
    }

    pub fn total(&self) -> u64 {
        self.too_large_unhashed + self.r2_read_failed + self.b2_head_failed
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// Objects per outcome.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub ok: u64,
    pub missing: u64,
    pub mismatch: u64,
    pub lock_short: u64,
    /// Every `unreadable` object, the sum of `unreadable_by_reason`.
    pub unreadable: u64,
    /// `unreadable` by why. Left out when there are none, so a report without unreadable
    /// objects (and its digest) reads as before, and an older report parses.
    #[serde(default, skip_serializing_if = "UnreadableByReason::is_empty")]
    pub unreadable_by_reason: UnreadableByReason,
}

impl Counts {
    /// One object by its outcome. An `unreadable` one counted here has no reason: the Worker
    /// counts those with [`Counts::add_unreadable`].
    pub fn add(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Ok => self.ok += 1,
            Outcome::Missing => self.missing += 1,
            Outcome::Mismatch => self.mismatch += 1,
            Outcome::LockShort => self.lock_short += 1,
            Outcome::Unreadable => self.unreadable += 1,
        }
    }

    /// One `unreadable` object, and why.
    pub fn add_unreadable(&mut self, reason: UnreadableReason) {
        self.unreadable += 1;
        self.unreadable_by_reason.add(reason);
    }

    pub fn merge(&mut self, other: &Counts) {
        self.ok += other.ok;
        self.missing += other.missing;
        self.mismatch += other.mismatch;
        self.lock_short += other.lock_short;
        self.unreadable += other.unreadable;
        self.unreadable_by_reason.merge(&other.unreadable_by_reason);
    }

    pub fn total(&self) -> u64 {
        self.ok + self.missing + self.mismatch + self.lock_short + self.unreadable
    }

    /// Whether every object counted is `ok`.
    pub fn all_ok(&self) -> bool {
        self.total() == self.ok
    }
}

/// An object's SHA-256 without reading it: from its key when the key carries it
/// (`blobs/sha256/{2}/{2}/{64}`, exactly [`crate::blob_key`] of it), else from its R2 checksum
/// metadata (`checksum`, lowercase hex), else `None` and the Worker hashes it.
pub fn known_sha(key: &str, checksum: Option<&str>) -> Option<String> {
    if let Some(sha) = key.rsplit('/').next()
        && datastore::is_sha256(sha)
        && key == crate::blob_key(sha)
    {
        return Some(sha.to_string());
    }
    checksum
        .map(str::to_ascii_lowercase)
        .filter(|sha| datastore::is_sha256(sha))
}

/// One listed R2 object, as a verify page decides how to find its SHA-256.
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    pub key: &'a str,
    pub etag: &'a str,
    pub size: u64,
    /// Its R2 SHA-256 checksum (lowercase hex), when its `HEAD` gave one.
    pub checksum: Option<&'a str>,
    /// Whether its R2 `HEAD` failed, or found it gone.
    pub head_failed: bool,
}

/// Where a verify page gets one object's SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaSource {
    /// From its key, its R2 checksum, or an earlier delivery's [`LargeHashing`].
    Known(String),
    /// Hash it now, in the page: at most [`HASH_MAX_BYTES`].
    HashInline,
    /// Hash it on its own queue messages first ([`LargeHashing`]): at most
    /// [`LARGE_HASH_MAX_BYTES`].
    Defer,
    /// It cannot be found.
    Unreadable(UnreadableReason),
}

/// How a page finds `object`'s SHA-256: its key, else its R2 checksum, else a hash, inline up to
/// [`HASH_MAX_BYTES`], from `hashed` (an earlier [`LargeHashing`] of this very version, by key,
/// ETag and size) up to [`LARGE_HASH_MAX_BYTES`], else deferred to one. Never guessed.
pub fn sha_source(object: &Candidate<'_>, hashed: &[Hashed]) -> ShaSource {
    if let Some(sha) = known_sha(object.key, None) {
        return ShaSource::Known(sha);
    }
    if object.head_failed {
        return ShaSource::Unreadable(UnreadableReason::R2ReadFailed);
    }
    if let Some(sha) = known_sha(object.key, object.checksum) {
        return ShaSource::Known(sha);
    }
    if object.size <= HASH_MAX_BYTES {
        return ShaSource::HashInline;
    }
    if object.size > LARGE_HASH_MAX_BYTES {
        return ShaSource::Unreadable(UnreadableReason::TooLargeUnhashed);
    }
    match hashed
        .iter()
        .find(|h| h.key == object.key && h.etag == object.etag && h.size == object.size)
    {
        Some(Hashed {
            sha256: Some(sha), ..
        }) => ShaSource::Known(sha.clone()),
        Some(Hashed { sha256: None, .. }) => ShaSource::Unreadable(UnreadableReason::R2ReadFailed),
        None => ShaSource::Defer,
    }
}

/// What a verify page does with its listed objects: check them all now (each one's
/// [`ShaSource`], in order), or first hash the large ones on their own queue messages. A page
/// with any object to defer writes nothing (no summary, part, progress or next page): it runs
/// again, from the same listing, once every deferred object has a result. So a run never
/// finishes, nor counts a page, while a deferred object is pending.
#[derive(Debug, PartialEq, Eq)]
pub enum PageStep {
    Check(Vec<ShaSource>),
    Defer(LargeHashing),
}

pub fn page_step(objects: &[Candidate<'_>], hashed: &[Hashed]) -> PageStep {
    let sources: Vec<ShaSource> = objects.iter().map(|o| sha_source(o, hashed)).collect();
    let pending: Vec<LargeObject> = objects
        .iter()
        .zip(&sources)
        .filter(|(_, s)| **s == ShaSource::Defer)
        .map(|(o, _)| LargeObject {
            key: o.key.into(),
            etag: o.etag.into(),
            size: o.size,
        })
        .collect();
    if pending.is_empty() {
        PageStep::Check(sources)
    } else {
        PageStep::Defer(LargeHashing::new(pending, hashed.to_vec()))
    }
}

/// A large object to hash: one R2 version, by key, ETag and size. Carried only in queue
/// messages, never written to the Jobs audit.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LargeObject {
    pub key: String,
    pub etag: String,
    pub size: u64,
}

/// A large object's result: its SHA-256, or none when it could not be read.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hashed {
    pub key: String,
    pub etag: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Hashing one page's large objects, one bounded range ([`LARGE_HASH_STEP_BYTES`]) per
/// delivery, as the backup copy path hashes its multipart objects: the SHA-256 chaining state
/// is checkpointed at a block boundary ([`BackupDigest`]) between deliveries. The whole state
/// rides in the `VerifyLarge` message, so a redelivered message reads the same range from the
/// same state and sends the same next message: nothing counts twice.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LargeHashing {
    /// Still to hash; the first is being hashed.
    pub pending: Vec<LargeObject>,
    /// The first pending object's digest so far.
    pub digest: BackupDigest,
    /// Results so far, with those of earlier deferrals of the same page.
    pub hashed: Vec<Hashed>,
}

impl LargeHashing {
    pub fn new(pending: Vec<LargeObject>, hashed: Vec<Hashed>) -> Self {
        Self {
            pending,
            digest: BackupDigest::default(),
            hashed,
        }
    }

    /// The object being hashed.
    pub fn current(&self) -> Option<&LargeObject> {
        self.pending.first()
    }

    /// Whether every deferred object has a result.
    pub fn done(&self) -> bool {
        self.pending.is_empty()
    }

    /// The next range of the current object to read: `(offset, length)`.
    pub fn next_range(&self) -> Option<(u64, u64)> {
        let object = self.current()?;
        let offset = self.digest.bytes();
        let left = object.size.checked_sub(offset).filter(|l| *l > 0)?;
        Some((offset, left.min(LARGE_HASH_STEP_BYTES)))
    }

    /// A hasher for the next range, to stream its bytes through.
    pub fn hasher(&self) -> RangeHasher {
        RangeHasher::new(self.digest.clone())
    }

    /// The next range was read through `hasher`: the digest moves on, or, after the last range,
    /// the object gets its SHA-256. A range that read other than its length marks the object
    /// `r2_read_failed` (it changed). `None` when nothing is pending or the checkpoint is bad.
    pub fn range_read(&mut self, hasher: RangeHasher) -> Option<()> {
        let (offset, length) = self.next_range()?;
        let size = self.current()?.size;
        if hasher.read() != length {
            self.fail_current();
            return Some(());
        }
        if offset + length == size {
            let sha = hasher.finish()?;
            self.complete(Some(sha));
        } else {
            self.digest = hasher.checkpoint()?;
        }
        Some(())
    }

    /// The current object could not be read: it is `r2_read_failed`, and hashing moves on.
    pub fn fail_current(&mut self) {
        self.complete(None);
    }

    fn complete(&mut self, sha256: Option<String>) {
        if self.pending.is_empty() {
            return;
        }
        let object = self.pending.remove(0);
        self.hashed.push(Hashed {
            key: object.key,
            etag: object.etag,
            size: object.size,
            sha256,
        });
        self.digest = BackupDigest::default();
    }
}

/// Streams one range of an object through SHA-256 in whatever chunks R2 sends: whole blocks go
/// to the [`BackupDigest`], the rest (under one block) waits for the next chunk.
#[derive(Clone, Debug)]
pub struct RangeHasher {
    digest: BackupDigest,
    carry: Vec<u8>,
    read: u64,
}

const BLOCK: usize = 64;

impl RangeHasher {
    pub fn new(digest: BackupDigest) -> Self {
        Self {
            digest,
            carry: Vec::with_capacity(BLOCK),
            read: 0,
        }
    }

    /// The range's bytes read so far.
    pub fn read(&self) -> u64 {
        self.read
    }

    pub fn update(&mut self, mut chunk: &[u8]) -> Option<()> {
        self.read += chunk.len() as u64;
        if !self.carry.is_empty() {
            let take = (BLOCK - self.carry.len()).min(chunk.len());
            self.carry.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
            if self.carry.len() < BLOCK {
                return Some(());
            }
            self.digest.update(&self.carry)?;
            self.carry.clear();
        }
        let full = chunk.len() / BLOCK * BLOCK;
        self.digest.update(&chunk[..full])?;
        self.carry.extend_from_slice(&chunk[full..]);
        Some(())
    }

    /// The digest after a range that is not the object's last: it must end on a block.
    pub fn checkpoint(self) -> Option<BackupDigest> {
        self.carry.is_empty().then_some(self.digest)
    }

    /// The object's SHA-256, after its last range.
    pub fn finish(self) -> Option<String> {
        self.digest.finish(&self.carry)
    }
}

/// The R2 key as a backup object's `x-amz-meta-pigeon-r2-key` carries it: base64url, unpadded.
pub fn encoded_key(key: &str) -> String {
    URL_SAFE_NO_PAD.encode(key.as_bytes())
}

/// What a B2 `HEAD` of a backup object answered, by its headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct B2Head {
    /// `content-length`.
    pub length: Option<u64>,
    /// `x-amz-meta-sha256`.
    pub sha256: Option<String>,
    /// `x-amz-meta-pigeon-r2-key` ([`encoded_key`]).
    pub r2_key: Option<String>,
    /// `x-amz-object-lock-mode`.
    pub lock_mode: Option<String>,
    /// `x-amz-object-lock-retain-until-date`, ISO 8601.
    pub retain_until: Option<String>,
}

impl B2Head {
    /// The retain-until as ms since the epoch, under an active Governance or Compliance lock.
    pub fn locked_until_ms(&self) -> Option<u64> {
        match self
            .lock_mode
            .as_deref()
            .map(str::to_ascii_uppercase)
            .as_deref()
        {
            Some("GOVERNANCE" | "COMPLIANCE") => iso_ms(self.retain_until.as_deref()?),
            _ => None,
        }
    }
}

/// The milliseconds in `days` days.
pub fn days_ms(days: u32) -> u64 {
    u64::from(days) * 86_400_000
}

/// One object's outcome: `head` is B2's answer for its backup name (`None`: 404), `size` and
/// `sha` the R2 object's. The lock must hold at least `min_days` from `now_ms`.
pub fn classify(
    key: &str,
    size: u64,
    sha: &str,
    head: Option<&B2Head>,
    now_ms: u64,
    min_days: u32,
) -> Outcome {
    let Some(head) = head else {
        return Outcome::Missing;
    };
    if head.length != Some(size)
        || head.sha256.as_deref() != Some(sha)
        || head.r2_key.as_deref() != Some(encoded_key(key).as_str())
    {
        return Outcome::Mismatch;
    }
    match head.locked_until_ms() {
        Some(until) if until >= now_ms.saturating_add(days_ms(min_days)) => Outcome::Ok,
        _ => Outcome::LockShort,
    }
}

/// Milliseconds since the epoch of an ISO 8601 UTC time, `YYYY-MM-DDTHH:MM:SS[.fff…]Z` (or
/// `+00:00`); `None` for anything else.
pub fn iso_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let (body, rest) = text.split_at(text.find(['Z', 'z', '+']).unwrap_or(text.len()));
    if !matches!(rest, "Z" | "z" | "+00:00" | "+0000") {
        return None;
    }
    let (date, time) = body.split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, fraction) = match time.split_once('.') {
        Some((hms, f)) => (hms, Some(f)),
        None => (time, None),
    };
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let minute: u64 = t.next()?.parse().ok()?;
    let second: u64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let millis = match fraction {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let digits: String = f.chars().chain("000".chars()).take(3).collect();
            digits.parse::<u64>().ok()?
        }
        Some(_) => return None,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds =
        days.checked_mul(86_400)? + i64::try_from(hour * 3600 + minute * 60 + second).ok()?;
    u64::try_from(seconds)
        .ok()?
        .checked_mul(1000)?
        .checked_add(millis)
}

/// The bucket-level checks, once per run: the bucket is private, has default Governance
/// retention, the key has no delete, bypass or retention-change rights, and no lifecycle rule
/// hides or deletes files under `backup/`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BucketChecks {
    pub private: bool,
    pub governance: bool,
    /// The key's rights are exactly the backup's (`datastore::backup_key_scope`): none to
    /// delete, bypass governance or change retention.
    pub key_rights: bool,
    /// No lifecycle rule hides or deletes files under `backup/`.
    pub lifecycle: bool,
    /// Why each failed check failed, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

impl BucketChecks {
    /// The checks of B2's answers: the bucket's ACL and Object Lock configuration (S3 XML), the
    /// key's `allowed` (from `b2_authorize_account`) and the bucket's `lifecycleRules` (from
    /// `b2_list_buckets`, which `readBuckets` allows).
    pub fn of(acl: &str, lock: &str, allowed: &Value, bucket: &str, lifecycle: &Value) -> Self {
        let mut checks = Self {
            private: datastore::backup_is_private(acl),
            governance: datastore::backup_governance(lock),
            key_rights: datastore::backup_key_scope(allowed, bucket),
            lifecycle: true,
            problems: Vec::new(),
        };
        if !checks.private {
            checks
                .problems
                .push("the B2 backup bucket is not private".into());
        }
        if !checks.governance {
            checks
                .problems
                .push("the B2 backup bucket has no default Governance retention".into());
        }
        if !checks.key_rights {
            checks.problems.push(
                "the B2 key has rights beyond the backup's (delete, governance bypass, \
                 retention change or another bucket)"
                    .into(),
            );
        }
        if let Some(why) = lifecycle_problem(lifecycle) {
            checks.lifecycle = false;
            checks.problems.push(why);
        }
        checks
    }

    pub fn passed(&self) -> bool {
        self.private && self.governance && self.key_rights && self.lifecycle
    }
}

/// Why the bucket's lifecycle rules (B2's `lifecycleRules`) could lose a backup object: a rule
/// whose prefix covers `backup/` and that hides or deletes files. The only rule allowed there
/// cancels unfinished multipart uploads (`daysFromStartingToCancelingUnfinishedLargeFiles`).
/// `None` when nothing can.
pub fn lifecycle_problem(rules: &Value) -> Option<String> {
    let rules = match rules {
        Value::Null => return None,
        Value::Array(rules) => rules,
        _ => return Some("the B2 bucket's lifecycle rules could not be read".into()),
    };
    for rule in rules {
        let prefix = rule["fileNamePrefix"].as_str().unwrap_or_default();
        // A rule applies to every file whose name starts with its prefix.
        let covers = "backup/v1/".starts_with(prefix) || prefix.starts_with("backup/");
        if !covers {
            continue;
        }
        let set = |field: &str| !rule[field].is_null();
        if set("daysFromUploadingToHiding") || set("daysFromHidingToDeleting") {
            let shown = if prefix.is_empty() {
                "(every file)"
            } else {
                prefix
            };
            return Some(format!(
                "a B2 lifecycle rule on prefix {shown} hides or deletes backup files: only a \
                 rule that cancels unfinished multipart uploads may cover backup/"
            ));
        }
    }
    None
}

/// Where a run's manifest lives in B2: `backup/v1/manifests/<generation>/`.
pub fn manifest_prefix(generation: &str) -> String {
    format!("backup/v1/manifests/{generation}/")
}

/// Page `page`'s manifest part: `part-NNNNN.jsonl`.
pub fn part_name(page: u32) -> String {
    format!("part-{page:05}.jsonl")
}

/// The manifest's index, after its last part.
pub const INDEX: &str = "index.json";

/// A run's generation: the ms it was requested at, in decimal. Plain, so a path holds it.
pub fn valid_generation(generation: &str) -> bool {
    (1..=20).contains(&generation.len()) && generation.bytes().all(|b| b.is_ascii_digit())
}

/// One manifest line: what a restore needs to rebuild the object exactly, without pigeon's D1.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestLine {
    /// The R2 key.
    pub key: String,
    /// The B2 name (`datastore::backup_object_key`).
    pub b2: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_metadata: BTreeMap<String, String>,
    pub uploaded_ms: u64,
}

impl ManifestLine {
    pub fn new(
        key: &str,
        size: u64,
        sha: &str,
        content_type: Option<String>,
        custom_metadata: BTreeMap<String, String>,
        uploaded_ms: u64,
    ) -> Self {
        Self {
            key: key.into(),
            b2: datastore::backup_object_key(key, sha),
            size,
            sha256: sha.into(),
            content_type,
            custom_metadata,
            uploaded_ms,
        }
    }
}

/// A part's body: one JSON line each, in listing order.
pub fn part_body(lines: &[ManifestLine]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&serde_json::to_string(line).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// A manifest part by its name, the SHA-256 of its bytes and its line count.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartRef {
    pub name: String,
    pub sha256: String,
    pub lines: u64,
}

impl PartRef {
    pub fn of(page: u32, body: &str, lines: u64) -> Self {
        Self {
            name: part_name(page),
            sha256: sha256_hex(body.as_bytes()),
            lines,
        }
    }
}

/// The digest of all parts: SHA-256 of `"<name> <sha256> <lines>\n"` per part, in order.
pub fn manifest_digest(parts: &[PartRef]) -> String {
    let mut text = String::new();
    for p in parts {
        text.push_str(&format!("{} {} {}\n", p.name, p.sha256, p.lines));
    }
    sha256_hex(text.as_bytes())
}

/// What a run has counted so far, carried from page to page in its queue message, so a page
/// delivered again computes the same totals (nothing counts twice).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    /// R2 objects listed.
    pub objects: u64,
    /// Their bytes.
    pub bytes: u64,
    pub counts: Counts,
    /// Manifest lines written.
    pub lines: u64,
    /// The newest R2 `uploaded` time seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_uploaded_ms: Option<u64>,
    /// The soonest retain-until among the `ok` copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_retain_until_ms: Option<u64>,
}

impl Totals {
    /// These totals with page `page` added.
    pub fn with(&self, page: &PageSummary) -> Self {
        let mut out = self.clone();
        out.objects += page.objects;
        out.bytes += page.bytes;
        out.counts.merge(&page.counts);
        out.lines += page.part.as_ref().map_or(0, |p| p.lines);
        out.newest_uploaded_ms = out.newest_uploaded_ms.max(page.newest_uploaded_ms);
        out.min_retain_until_ms = match (out.min_retain_until_ms, page.min_retain_until_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        out
    }
}

/// One page's results, kept in the Jobs audit: counts, bytes, times and its manifest part's
/// digest, never an object name.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PageSummary {
    pub page: u32,
    pub objects: u64,
    pub bytes: u64,
    pub counts: Counts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_uploaded_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_retain_until_ms: Option<u64>,
    /// Its manifest part; none for an empty page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<PartRef>,
}

/// The results of one page of objects: each object's outcome (with its manifest line, when its
/// SHA-256 is known) folded into a [`PageSummary`] and the part's body.
pub struct PageResults {
    pub page: u32,
    pub summary: PageSummary,
    pub lines: Vec<ManifestLine>,
}

impl PageResults {
    pub fn new(page: u32) -> Self {
        Self {
            page,
            summary: PageSummary {
                page,
                ..Default::default()
            },
            lines: Vec::new(),
        }
    }

    /// One object: its size, `uploaded_ms`, outcome, the retain-until of an `ok` copy, and its
    /// manifest line when its SHA-256 is known.
    pub fn add(
        &mut self,
        size: u64,
        uploaded_ms: u64,
        outcome: Outcome,
        retain_until_ms: Option<u64>,
        line: Option<ManifestLine>,
    ) {
        let s = &mut self.summary;
        s.objects += 1;
        s.bytes += size;
        s.counts.add(outcome);
        s.newest_uploaded_ms = s.newest_uploaded_ms.max(Some(uploaded_ms));
        if outcome == Outcome::Ok
            && let Some(until) = retain_until_ms
        {
            s.min_retain_until_ms = Some(s.min_retain_until_ms.map_or(until, |m| m.min(until)));
        }
        self.lines.extend(line);
    }

    /// One `unreadable` object and why: counted, with no manifest line (its SHA-256, and so its
    /// B2 name, is not known to be right).
    pub fn add_unreadable(&mut self, size: u64, uploaded_ms: u64, reason: UnreadableReason) {
        let s = &mut self.summary;
        s.objects += 1;
        s.bytes += size;
        s.counts.add_unreadable(reason);
        s.newest_uploaded_ms = s.newest_uploaded_ms.max(Some(uploaded_ms));
    }

    /// The part's body and the finished summary (with its part, when it has lines).
    pub fn finish(mut self) -> (Option<String>, PageSummary) {
        if self.lines.is_empty() {
            return (None, self.summary);
        }
        let body = part_body(&self.lines);
        self.summary.part = Some(PartRef::of(self.page, &body, self.lines.len() as u64));
        (Some(body), self.summary)
    }
}

/// The manifest's `index.json`: its parts, totals and the digest of all parts.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub schema_version: u8,
    pub generation: String,
    /// The B2 name layout its lines point into.
    pub layout: String,
    pub parts: Vec<PartRef>,
    pub totals: Totals,
    /// [`manifest_digest`] of `parts`.
    pub digest: String,
}

impl Index {
    pub fn new(generation: &str, parts: Vec<PartRef>, totals: Totals) -> Self {
        Self {
            schema_version: 1,
            generation: generation.into(),
            layout: "backup/v1/<sha256 of R2 key>/<sha256 of bytes>".into(),
            digest: manifest_digest(&parts),
            parts,
            totals,
        }
    }
}

/// Where a run's report, progress and page summaries live in the instance's Jobs audit
/// bucket, escaped as the receipts' keys escape the instance.
pub fn audit_prefix(instance: &str, generation: &str) -> String {
    format!(
        "audit/v1/instances/{}/dehydrate/{generation}/",
        instance.replace('/', "%2F")
    )
}

pub fn report_key(instance: &str, generation: &str) -> String {
    format!("{}report.json", audit_prefix(instance, generation))
}

pub fn progress_key(instance: &str, generation: &str) -> String {
    format!("{}progress.json", audit_prefix(instance, generation))
}

pub fn page_key(instance: &str, generation: &str, page: u32) -> String {
    format!("{}pages/{page:05}.json", audit_prefix(instance, generation))
}

/// The page-summaries prefix, listed for the index.
pub fn pages_prefix(instance: &str, generation: &str) -> String {
    format!("{}pages/", audit_prefix(instance, generation))
}

/// A run's progress after each page: the pages done and the totals so far. No name.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub schema_version: u8,
    pub generation: String,
    pub pages_done: u32,
    pub totals: Totals,
    pub bucket_checks: BucketChecks,
    pub updated_ms: u64,
}

/// Whether page `page` of a run was already done by an earlier delivery (`progress` says
/// more pages are done): it is acknowledged and skipped, so a resumed check never repeats
/// work it finished. A redelivered page that was not finished is run again from the same
/// message and writes the same results.
pub fn already_done(progress: Option<&Progress>, generation: &str, page: u32) -> bool {
    progress.is_some_and(|p| p.generation == generation && p.pages_done > page)
}

/// The run's report in the Jobs audit: totals per outcome, bytes, the manifest's digest, the
/// R2 count and newest `uploaded` time, the frozen-since time and the generation. No name.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub schema_version: u8,
    pub instance: String,
    pub generation: String,
    pub frozen_since_ms: u64,
    pub requested_ms: u64,
    pub finished_ms: u64,
    pub min_retention_days: u32,
    pub bucket_checks: BucketChecks,
    /// R2 objects listed, and their bytes.
    pub r2_objects: u64,
    pub bytes: u64,
    pub counts: Counts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_uploaded_ms: Option<u64>,
    /// The soonest retain-until among the `ok` copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_retain_until_ms: Option<u64>,
    /// The manifest, when the run reached its end: its index's B2 name and digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ManifestRef>,
    /// Why the run stopped before its end, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

/// Where a run's manifest is in B2, and its digest.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestRef {
    pub bucket: String,
    pub index: String,
    pub parts: u32,
    pub digest: String,
}

impl Report {
    /// Whether the run proves the backup: it reached its end, the bucket passed its checks and
    /// every object is `ok`.
    pub fn verified(&self) -> bool {
        self.stopped.is_none()
            && self.manifest.is_some()
            && self.bucket_checks.passed()
            && self.counts.all_ok()
            && self.counts.total() == self.r2_objects
    }

    /// The report's digest, which the record and the deletion's approval bind.
    pub fn digest(&self) -> String {
        sha256_hex(serde_json::to_string(self).unwrap_or_default().as_bytes())
    }
}

/// Whether the R2 bucket is as the report saw it: the same object count and newest `uploaded`
/// time, compared to the second (the provider's listing and the Worker's binding may differ in
/// sub-second precision).
pub fn fresh(report: &Report, objects: u64, newest_uploaded_ms: Option<u64>) -> bool {
    report.r2_objects == objects
        && report.newest_uploaded_ms.map(|ms| ms / 1000) == newest_uploaded_ms.map(|ms| ms / 1000)
}

/// What emptying left of a bucket the report saw: no more objects and none newer, so only
/// deletions happened since (an interrupted emptying, resumed).
pub fn only_deleted_since(report: &Report, objects: u64, newest_uploaded_ms: Option<u64>) -> bool {
    objects <= report.r2_objects
        && match (newest_uploaded_ms, report.newest_uploaded_ms) {
            (None, _) => true,
            (Some(now), Some(then)) => now / 1000 <= then / 1000,
            (Some(_), None) => false,
        }
}

/// `ms` since the epoch as an ISO 8601 UTC time to the second, `YYYY-MM-DDTHH:MM:SSZ`.
pub fn ms_iso(ms: u64) -> String {
    let seconds = ms / 1000;
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // The civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}
