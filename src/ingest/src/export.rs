//! The Data export (docs/plans/data-export.md): a one-off copy of the store into a B2 bucket of
//! its own, as real files under their real names, grouped by type (`pdf/`, `jpg/`, `docx/` …),
//! with a root index from every backup path to every original path. This module is pure: the
//! binding the plan approves, the names, the type folders, the mail names, the object headers,
//! the index lines, the D1 schema and statements, and the report. The Data Worker
//! (`src/data-worker/src/export.rs`) does the I/O.
//!
//! One object per distinct content (SHA-256). Its name is its first sighting's name; a
//! different content with the same name in the same folder gets `-<first 8 hex of its
//! SHA-256>` before its extension. A zip opened completely is not written: its members are.
//! Mail is `eml/YYYY-MM-DD-<uuid>.eml`, the UUID derived from the message's SHA-256.

use serde::{Deserialize, Serialize};

pub mod native;

/// The plain-text binding the plan gives the Data Worker: the approved export, as JSON.
pub const BINDING: &str = "EXPORT";
/// The Secrets Store binding of the export bucket's B2 key.
pub const KEYS_BINDING: &str = "EXPORT_B2_KEYS";

/// Objects at most this size are copied in one `PUT` inside a copy page; larger ones in parts,
/// on their own deliveries.
pub const SINGLE_MAX: u64 = 16 * 1024 * 1024;
/// A multipart part's size: the backup's own.
pub const PART_BYTES: u64 = 16 * 1024 * 1024;
/// The parts one large-copy delivery uploads.
pub const PARTS_PER_DELIVERY: u32 = 4;
/// S3's part count limit.
pub const MAX_PARTS: u64 = 10_000;
/// Blobs named per naming page.
pub const NAME_PAGE: u32 = 80;
/// Rows a copy page reads; it stops early past [`COPY_PAGE_BYTES`].
pub const COPY_PAGE: u32 = 48;
/// Bytes a copy page copies before it hands on to the next page.
pub const COPY_PAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Rows of an index file read per D1 query.
pub const INDEX_ROWS: u32 = 2_000;
/// An index part is at least this many bytes, except the last (S3's minimum is 5 MiB).
pub const INDEX_PART_MIN: usize = 6 * 1024 * 1024;
/// How long the index waits between checks for large copies still running.
pub const WAIT_SECONDS: u32 = 300;
/// The checks it makes before it counts large copies still running as lost: a day.
pub const WAIT_MAX: u32 = 288;
/// Longest name kept in a folder, in bytes, before `-<sha8>` and the extension.
pub const NAME_MAX: usize = 180;

/// The D1 migration that adds the export's tables to the store's main database.
pub const MIGRATION: &str = "0015_export";
/// The copy lanes' cursors ([`LANES_SCHEMA`]).
pub const LANES_MIGRATION: &str = "0016_export_lanes";
/// One row per copy lane: how far it has copied, and whether it is done; lane `-1` marks that
/// the index was claimed (by the last lane to finish).
pub const LANES_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS export_lanes (
  lane INTEGER PRIMARY KEY,
  after_seq INTEGER NOT NULL DEFAULT 0,
  done INTEGER NOT NULL DEFAULT 0
)";

/// One sample of B2's own words per failure reason ([`SAMPLES_SCHEMA`]).
pub const SAMPLES_MIGRATION: &str = "0017_export_failure_samples";
/// The first redacted detail ([`redact_detail`]) seen for each failed row's reason in a run:
/// the report shows it beside the count, so a refusal says why in B2's words.
pub const SAMPLES_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS export_failure_samples (
  reason TEXT PRIMARY KEY,
  detail TEXT NOT NULL
)";
/// Keep `?2` as the sample of reason `?1`, unless the run has one already.
pub const RECORD_SAMPLE: &str =
    "INSERT OR IGNORE INTO export_failure_samples (reason, detail) VALUES (?1, ?2)";
/// The samples of reasons rows still fail with, at most 100.
pub const REPORT_SAMPLES: &str = "SELECT reason AS k, detail AS d FROM export_failure_samples \
WHERE reason IN (SELECT reason FROM export_objects WHERE state = 'failed') ORDER BY reason LIMIT 100";
/// The longest sample detail kept, in characters.
pub const SAMPLE_MAX: usize = 240;

/// Each large copy's chain and when it last moved ([`LARGE_SCHEMA`]).
pub const LARGE_MIGRATION: &str = "0018_export_large";
/// One row per large copy queued: its `chain` (raised each time it is queued, so a copy queued
/// again stops the earlier one: [`TOUCH_LARGE`]), how often the index wait queued it again
/// (`requeues`), when a delivery last moved it (`touched_ms`), how often it waited out B2 and
/// how many parts are up. The index wait reads it to find a copy that went quiet.
pub const LARGE_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS export_large (
  sha256 TEXT PRIMARY KEY,
  chain INTEGER NOT NULL DEFAULT 0,
  requeues INTEGER NOT NULL DEFAULT 0,
  touched_ms INTEGER NOT NULL DEFAULT 0,
  deferrals INTEGER NOT NULL DEFAULT 0,
  parts INTEGER NOT NULL DEFAULT 0
)";
/// A copy pass queues large copy `?1` at `?2`: a new chain, nothing requeued. Answers `chain`.
pub const START_LARGE: &str = "INSERT INTO export_large (sha256, chain, requeues, touched_ms, \
deferrals, parts) VALUES (?1, 1, 0, ?2, 0, 0) ON CONFLICT(sha256) DO UPDATE SET \
chain = export_large.chain + 1, requeues = 0, touched_ms = ?2, deferrals = 0, parts = 0 \
RETURNING chain";
/// A large copy queued again (`?1` at `?2`), its earlier chain stopped: answers `chain` and
/// `requeues`.
pub const REQUEUE_LARGE: &str = "INSERT INTO export_large (sha256, chain, requeues, touched_ms, \
deferrals, parts) VALUES (?1, 1, 1, ?2, 0, 0) ON CONFLICT(sha256) DO UPDATE SET \
chain = export_large.chain + 1, requeues = export_large.requeues + 1, touched_ms = ?2, \
deferrals = 0, parts = 0 RETURNING chain, requeues";
/// A delivery of large copy `?1` on chain `?2` moved it at `?3` (`?4` deferrals, `?5` parts
/// up). Answers its `chain` when it is still the copy's own; no row when it was queued again,
/// so this one stops. A copy queued before chains (chain 0, no row) is its own.
pub const TOUCH_LARGE: &str = "INSERT INTO export_large (sha256, chain, requeues, touched_ms, \
deferrals, parts) VALUES (?1, ?2, 0, ?3, ?4, ?5) ON CONFLICT(sha256) DO UPDATE SET \
touched_ms = excluded.touched_ms, deferrals = excluded.deferrals, parts = excluded.parts \
WHERE export_large.chain = excluded.chain RETURNING chain";
/// The large copies still queued, with how each last moved (no row: queued before chains),
/// through `export_objects_state`.
pub const SELECT_QUEUED: &str = "SELECT o.seq, o.sha256, o.path, o.r2_key, o.size, \
o.content_type, o.modified, o.folder, l.chain, l.requeues, l.touched_ms, l.deferrals, l.parts \
FROM export_objects o LEFT JOIN export_large l ON l.sha256 = o.sha256 \
WHERE o.state = 'queued' ORDER BY o.seq LIMIT 100";
/// A large copy that has not moved for this long is stuck: three times the longest a live one
/// rests ([`DEFER_SECONDS`]).
pub const LARGE_IDLE_MS: i64 = 45 * 60_000;
/// The index wait queues a stuck copy again this many times, then counts it as lost.
pub const LARGE_REQUEUES: i64 = 2;
/// `data_export_start` with `requeue` queues again a copy that has not moved for this long: a
/// live one rests at most [`DEFER_SECONDS`].
pub const REQUEUE_IDLE_MS: i64 = 20 * 60_000;

/// What the index wait does with a large copy still queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It moved within [`LARGE_IDLE_MS`]: wait on.
    Moving,
    /// Quiet: queue it again, a new chain.
    Requeue,
    /// Quiet after [`LARGE_REQUEUES`]: mark it failed (`lost`), for a retry.
    Lose,
}

/// The index wait's verdict on a queued copy last moved at `touched_ms` (none: queued before
/// chains, so never seen to move) and queued again `requeues` times, at `now_ms`.
pub fn large_verdict(touched_ms: Option<i64>, requeues: i64, now_ms: i64) -> Verdict {
    match touched_ms {
        Some(t) if now_ms - t < LARGE_IDLE_MS => Verdict::Moving,
        _ if requeues < LARGE_REQUEUES => Verdict::Requeue,
        _ => Verdict::Lose,
    }
}

/// Whether `requeue` takes a queued copy last moved at `touched_ms`, at `now_ms`.
pub fn requeue_wanted(touched_ms: Option<i64>, now_ms: i64) -> bool {
    touched_ms.is_none_or(|t| now_ms - t >= REQUEUE_IDLE_MS)
}

/// A failure's log detail fit for the report: every form of `path` B2 could echo (the whole
/// path, as is and percent-encoded, each segment of three bytes or more, and the name without
/// its extension) becomes `<name>`, then it is cut to [`SAMPLE_MAX`] characters. The report
/// names no file.
pub fn redact_detail(detail: &str, path: &str) -> String {
    let mut forms: Vec<String> = vec![
        path.to_string(),
        native::encode(path),
        path.replace(' ', "+"),
    ];
    for segment in path.split('/') {
        forms.push(segment.to_string());
        forms.push(native::encode(segment));
        forms.push(segment.replace(' ', "+"));
        if let Some((stem, _)) = segment.rsplit_once('.') {
            forms.push(stem.to_string());
            forms.push(native::encode(stem));
        }
    }
    forms.retain(|f| f.len() >= 3);
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms.dedup();
    let mut out = detail.to_string();
    for form in &forms {
        out = out.replace(form.as_str(), "<name>");
    }
    out.chars().take(SAMPLE_MAX).collect()
}

/// Copy lanes a new run makes, each its own chain of pages on the backup queue. A run keeps
/// the count it was made with ([`RUN_LANES`]), so a change deployed mid-run applies from the
/// next run.
pub const COPY_LANES: u32 = 8;
/// A copying run with lanes still open and no progress for this long has lost them: their
/// steps went to the dead-letter queue, or were never queued. `data_export_start` with
/// `resume` queues each open lane again where it stands ([`resume_steps`]).
pub const STALLED_MS: u64 = 2 * 3_600_000;

/// How many lanes the running copy was made with: its lane cursors (lane `-1` marks the
/// index's claim, not a lane). Every cursor is made before any page is queued, so the count
/// does not change while the run copies.
pub const RUN_LANES: &str = "SELECT COUNT(*) AS n FROM export_lanes WHERE lane >= 0";
/// The lanes not yet done, with where each stands.
pub const OPEN_LANES: &str =
    "SELECT lane, after_seq FROM export_lanes WHERE lane >= 0 AND done = 0 ORDER BY lane";

/// The lane count a page reads with: the run's ([`RUN_LANES`]), or [`COPY_LANES`] when the
/// run has none recorded.
pub fn run_lanes(counted: i64) -> u32 {
    u32::try_from(counted)
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(COPY_LANES)
}

/// The copy steps that resume a stalled run's open lanes, each at its cursor. A lane's page
/// is fixed by its cursor, and a page moves its lane by compare-and-swap, so a lane resumed
/// this way copies nothing twice; its page count restarts from 0 (it only labels progress).
pub fn resume_steps(open: &[(u32, i64)]) -> Vec<Step> {
    open.iter()
        .map(|(lane, after_seq)| Step::Copy {
            after_seq: *after_seq,
            page: 0,
            lane: Some(*lane),
        })
        .collect()
}

/// The steps that pick a stalled run up again, by the phase its progress shows: a copy's open
/// lanes at their cursors ([`resume_steps`]); a retry's open lane, or (its lane done) the
/// index; and an index wait, the index again. Empty when there is nothing to queue.
pub fn resume_plan(phase: &str, open: &[(u32, i64)]) -> Vec<Step> {
    let index = || Step::Index {
        file: IndexFile::Csv,
        cursor: IndexCursor::default(),
        upload_id: None,
        etags: Vec::new(),
        waits: 0,
    };
    match phase {
        "copying" => resume_steps(open),
        "retrying" if open.is_empty() => vec![index()],
        "retrying" => open
            .iter()
            .map(|(_, after_seq)| Step::Retry {
                after_seq: *after_seq,
                page: 0,
            })
            .collect(),
        "waiting" => vec![index()],
        _ => Vec::new(),
    }
}

/// The phases [`resume_plan`] picks up, each writing progress at every step, so two hours
/// without any means nothing of the run is queued.
pub const RESUMABLE: [&str; 3] = ["copying", "retrying", "waiting"];

/// A retry's one lane: [`Step::Retry`] pages move it like a copy lane, and the index is
/// claimed once it is done.
pub const RETRY_LANE: u32 = 0;
/// A finished run's retry ([`Step::Retry`]) starts here: the lanes afresh with only the retry's
/// own, the failure samples cleared, and a large copy left queued counted as still to copy.
pub const RETRY_START: &[&str] = &[
    "DELETE FROM export_lanes",
    "DELETE FROM export_failure_samples",
    "UPDATE export_objects SET state = 'named' WHERE state = 'queued'",
    "INSERT INTO export_lanes (lane, after_seq, done) VALUES (0, 0, 0)",
];
/// A retry page's rows: those still to copy ([`copy_wanted`]) after `?1`, at most `?2`, found
/// through `export_objects_state` so the copied ones are never read.
pub const SELECT_RETRY: &str = "SELECT seq, sha256, path, r2_key, size, content_type, modified, \
state FROM export_objects WHERE state IN ('named', 'failed', 'missing') AND seq > ?1 \
ORDER BY seq LIMIT ?2";
/// The stored blobs. Every blob a run names has one row, so more blobs than the last report's
/// rows not from mail ([`named_blobs`]) means some arrived after the naming: a retry, which
/// copies only named rows, is refused then. A count, not a join: one join of a million blobs
/// against their rows is more than D1 lets one query use.
pub const COUNT_BLOBS: &str = "SELECT COUNT(*) AS n FROM index_blobs";

/// The blobs a finished run named: its report's rows of every origin but mail.
pub fn named_blobs(report: &Report) -> i64 {
    report
        .by_origin
        .iter()
        .filter(|(origin, _)| origin.as_str() != "mail")
        .map(|(_, t)| t.objects as i64)
        .sum()
}

/// Export steps of one queue batch run at most this many at once.
pub const BATCH_CONCURRENCY: usize = 2;
/// A retried export step waits this long per delivery so far ...
pub const RETRY_DELAY_STEP_S: u32 = 30;
/// ... up to this long, so a busy B2 gets room to recover.
pub const RETRY_DELAY_MAX_S: u32 = 300;

/// How long a failed export step waits before its next delivery, after `attempts` deliveries
/// (counted from 1): [`RETRY_DELAY_STEP_S`] each, at most [`RETRY_DELAY_MAX_S`].
pub fn retry_delay_seconds(attempts: u32) -> u32 {
    attempts
        .max(1)
        .saturating_mul(RETRY_DELAY_STEP_S)
        .min(RETRY_DELAY_MAX_S)
}
/// The export's tables: one row per distinct content to write (`export_objects`), and the zips
/// that have members (`export_parents`), filled once per naming pass.
pub const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS export_objects (
  sha256 TEXT PRIMARY KEY,
  seq INTEGER NOT NULL UNIQUE,
  path TEXT NOT NULL,
  path_key TEXT NOT NULL UNIQUE,
  folder TEXT NOT NULL,
  r2_key TEXT NOT NULL,
  size INTEGER NOT NULL,
  content_type TEXT NOT NULL,
  origin TEXT NOT NULL,
  source_id TEXT,
  renamed INTEGER NOT NULL,
  ext_added INTEGER NOT NULL,
  modified TEXT,
  state TEXT NOT NULL,
  reason TEXT
);
CREATE INDEX IF NOT EXISTS export_objects_state ON export_objects (state, seq);
CREATE TABLE IF NOT EXISTS export_parents (sha256 TEXT PRIMARY KEY)";

/// What an export does when it runs: name and count only, or copy too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Names every object and writes the report; copies nothing to B2.
    DryRun,
    /// Names, copies, writes the index files and the report.
    Run,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::DryRun => "dry_run",
            Mode::Run => "run",
        }
    }
}

/// The approved export as the Data Worker binds it ([`BINDING`]): the bucket, and the mode and
/// generation the plan approved. A message of another generation is dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub bucket: String,
    pub endpoint: String,
    pub region: String,
    pub mode: Mode,
    pub generation: String,
}

impl Binding {
    /// The binding for an approved export: its generation is [`generation`] of its fields.
    pub fn new(bucket: &str, endpoint: &str, region: &str, mode: Mode, round: u32) -> Self {
        Self {
            bucket: bucket.into(),
            endpoint: endpoint.trim_end_matches('/').into(),
            region: region.into(),
            mode,
            generation: generation(bucket, endpoint, mode, round),
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let b: Self = serde_json::from_str(text).ok()?;
        valid_generation(&b.generation).then_some(b)
    }
}

/// An export's generation: 16 hex of SHA-256 over `export-v1`, the bucket, its endpoint, the
/// mode and the record's `round`, so a new mode or round is a new run and the same is the same.
pub fn generation(bucket: &str, endpoint: &str, mode: Mode, round: u32) -> String {
    let text = format!(
        "export-v1\n{bucket}\n{}\n{}\n{round}",
        endpoint.trim_end_matches('/'),
        mode.as_str()
    );
    crate::datastore::sha256_hex(text.as_bytes())[..16].to_string()
}

pub fn valid_generation(g: &str) -> bool {
    g.len() == 16
        && g.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Where a row of `export_objects` came from, as stored in `origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// An ingested file.
    File,
    /// A member of an ingested zip.
    Member,
    /// A zip with members that was not opened completely: written whole, under `zip/`.
    ZipWhole,
    /// A zip opened completely: not written; its members are.
    Unpacked,
    /// A message the store received (`items`, `message/rfc822`).
    Mail,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::File => "file",
            Origin::Member => "member",
            Origin::ZipWhole => "zip_whole",
            Origin::Unpacked => "unpacked",
            Origin::Mail => "mail",
        }
    }
}

/// A row's state in `export_objects`.
pub mod state {
    /// Named, not copied yet.
    pub const NAMED: &str = "named";
    /// A large copy is running on its own deliveries.
    pub const QUEUED: &str = "queued";
    /// In B2 at its path, verified.
    pub const COPIED: &str = "copied";
    /// Neither R2 nor the backup holds its bytes.
    pub const MISSING: &str = "missing";
    /// The copy failed; `reason` says why.
    pub const FAILED: &str = "failed";
    /// Not written by design (a zip opened completely).
    pub const SKIPPED: &str = "skipped";
}

/// The flags on a zip's own line that say it was not opened completely, so its members are not
/// all stored and it is written whole.
pub const INCOMPLETE_FLAGS: &[&str] = &[
    "encrypted",
    "unsafe_path",
    "symlink",
    "bomb_suspect",
    "too_many_entries",
    "member_too_large",
    "depth_limit",
    "crc_mismatch",
    "unreadable",
    "not_opened",
    "over_spool",
    "too_large",
    "duplicate_names",
    "over_scratch",
];

/// Whether a sighting's `flags` (a JSON array of flag names) say its zip was not opened
/// completely. Unreadable flags count as incomplete.
pub fn incomplete(flags: &str) -> bool {
    match serde_json::from_str::<Vec<String>>(flags) {
        Ok(flags) => flags.iter().any(|f| INCOMPLETE_FLAGS.contains(&f.as_str())),
        Err(_) => !flags.trim().is_empty() && flags.trim() != "[]",
    }
}

/// What becomes of a zip blob: skipped (unpacked) when it has stored members and none of its
/// lines say it was opened partly; written whole otherwise. Any other blob is written.
pub fn zip_origin(folder: &str, has_members: bool, any_incomplete: bool) -> Option<Origin> {
    if folder != "zip" || !has_members {
        return None;
    }
    Some(if any_incomplete {
        Origin::ZipWhole
    } else {
        Origin::Unpacked
    })
}

/// One extension spelled one way: `jpeg` and `jpe` are `jpg`, `tif` is `tiff`, `htm` is `html`,
/// `yml` is `yaml`, `mpeg` is `mpg`, `markdown` is `md`. Lower case otherwise.
pub fn canonical_ext(ext: &str) -> String {
    let lower = ext.to_ascii_lowercase();
    match lower.as_str() {
        "jpeg" | "jpe" | "jfif" => "jpg".into(),
        "tif" => "tiff".into(),
        "htm" => "html".into(),
        "yml" => "yaml".into(),
        "mpeg" => "mpg".into(),
        "markdown" => "md".into(),
        _ => lower,
    }
}

/// The extension of `name` as written, if it has one a folder can be made of: after the last
/// `.`, not a leading dot, 1 to 10 ASCII letters or digits, at least one letter.
pub fn raw_ext(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.trim().is_empty()
        && (1..=10).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && ext.bytes().any(|b| b.is_ascii_alphabetic()))
    .then_some(ext)
}

const TYPES: &[(&str, &str)] = &[
    ("pdf", "application/pdf"),
    ("jpg", "image/jpeg"),
    ("png", "image/png"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("tiff", "image/tiff"),
    ("bmp", "image/bmp"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("svg", "image/svg+xml"),
    ("psd", "image/vnd.adobe.photoshop"),
    ("mp4", "video/mp4"),
    ("m4v", "video/x-m4v"),
    ("mov", "video/quicktime"),
    ("avi", "video/x-msvideo"),
    ("mkv", "video/x-matroska"),
    ("webm", "video/webm"),
    ("mpg", "video/mpeg"),
    ("wmv", "video/x-ms-wmv"),
    ("3gp", "video/3gpp"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("wav", "audio/wav"),
    ("aiff", "audio/aiff"),
    ("aif", "audio/aiff"),
    ("flac", "audio/flac"),
    ("ogg", "audio/ogg"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("doc", "application/msword"),
    ("xls", "application/vnd.ms-excel"),
    ("ppt", "application/vnd.ms-powerpoint"),
    ("odt", "application/vnd.oasis.opendocument.text"),
    ("ods", "application/vnd.oasis.opendocument.spreadsheet"),
    ("odp", "application/vnd.oasis.opendocument.presentation"),
    ("key", "application/vnd.apple.keynote"),
    ("pages", "application/vnd.apple.pages"),
    ("numbers", "application/vnd.apple.numbers"),
    ("rtf", "application/rtf"),
    ("epub", "application/epub+zip"),
    ("txt", "text/plain"),
    ("csv", "text/csv"),
    ("md", "text/markdown"),
    ("html", "text/html"),
    ("xml", "application/xml"),
    ("json", "application/json"),
    ("yaml", "application/yaml"),
    ("vcf", "text/vcard"),
    ("ics", "text/calendar"),
    ("eml", "message/rfc822"),
    ("zip", "application/zip"),
];

/// The content type of a canonical extension, if known.
pub fn type_of_ext(ext: &str) -> Option<&'static str> {
    TYPES.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

/// The one extension a sniffed content type stands for, if it stands for exactly one:
/// `application/octet-stream` stands for none.
pub fn ext_of_type(mime: &str) -> Option<&'static str> {
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let mut found = TYPES.iter().filter(|(_, t)| *t == mime).map(|(e, _)| *e);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// A file's type folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Typed {
    /// The folder: a canonical extension, `eml`, or `no-extension`.
    pub folder: String,
    /// The name with its extension, the extension canonical (`IMG_1.JPEG` → `IMG_1.jpg`).
    pub name: String,
    /// The extension was added from the content type: the name had none.
    pub ext_added: bool,
    /// The object's `Content-Type`.
    pub content_type: String,
}

/// The folder and name of a file called `raw` (already [`sanitize`]d) whose content sniffed as
/// `mime`: by its own extension first, since a sniff can say only `application/octet-stream`;
/// else by the one extension `mime` stands for; else `no-extension/`.
pub fn typed(raw: &str, mime: &str) -> Typed {
    let sniffed = mime.split(';').next().unwrap_or_default().trim();
    let sniffed =
        (!sniffed.is_empty() && sniffed != "application/octet-stream").then(|| sniffed.to_string());
    if let Some(ext) = raw_ext(raw) {
        let canonical = canonical_ext(ext);
        let stem = &raw[..raw.len() - ext.len() - 1];
        let content_type = type_of_ext(&canonical)
            .map(str::to_string)
            .or(sniffed)
            .unwrap_or_else(|| "application/octet-stream".into());
        return Typed {
            name: format!("{stem}.{canonical}"),
            folder: canonical,
            ext_added: false,
            content_type,
        };
    }
    if let Some(ext) = sniffed.as_deref().and_then(ext_of_type) {
        return Typed {
            folder: ext.into(),
            name: format!("{raw}.{ext}"),
            ext_added: true,
            content_type: sniffed.unwrap_or_default(),
        };
    }
    Typed {
        folder: NO_EXTENSION.into(),
        name: raw.into(),
        ext_added: false,
        content_type: sniffed.unwrap_or_else(|| "application/octet-stream".into()),
    }
}

/// The folder of files with no usable extension.
pub const NO_EXTENSION: &str = "no-extension";

/// The last path segment of `path`, after `/` or `\`.
pub fn base_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
}

/// A name safe as one B2 path segment, and whether it changed: no `/`, `\` or control
/// characters (each becomes `_`), no surrounding spaces, not `.` or `..`, at most
/// [`NAME_MAX`] bytes (the stem cut, the extension kept), and never empty (`unnamed`).
pub fn sanitize(raw: &str) -> (String, bool) {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    out = out.trim().to_string();
    if out.is_empty() || out == "." || out == ".." {
        out = "unnamed".into();
    }
    if out.len() > NAME_MAX {
        let ext = raw_ext(&out).map(|e| format!(".{e}")).unwrap_or_default();
        let mut end = NAME_MAX.saturating_sub(ext.len());
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out = format!("{}{ext}", out[..end].trim_end());
    }
    let changed = out != raw;
    (out, changed)
}

/// The path of a file named `name` in `folder`.
pub fn path(folder: &str, name: &str) -> String {
    format!("{folder}/{name}")
}

/// The path a content takes when another content already holds its plain path: `-<sha8>`
/// before the extension (`-<sha16>` with `wide`, should even that be taken).
pub fn collision_path(folder: &str, name: &str, sha256: &str, wide: bool) -> String {
    let tag = &sha256[..if wide { 16 } else { 8 }.min(sha256.len())];
    match raw_ext(name) {
        Some(ext) => {
            let stem = &name[..name.len() - ext.len() - 1];
            format!("{folder}/{stem}-{tag}.{ext}")
        }
        None => format!("{folder}/{name}-{tag}"),
    }
}

/// The key two paths collide on: case folded, since the files land on case-insensitive disks.
pub fn path_key(path: &str) -> String {
    path.to_lowercase()
}

/// A UUID (version 8, RFC 9562) from a SHA-256: the first 32 hex digits with the version and
/// variant bits set, so a message always gets the same one.
pub fn uuid_of(sha256: &str) -> String {
    let hex: Vec<u8> = sha256.bytes().take(32).collect();
    if hex.len() < 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return "00000000-0000-8000-8000-000000000000".into();
    }
    let mut h: Vec<char> = hex.iter().map(|b| b.to_ascii_lowercase() as char).collect();
    h[12] = '8';
    let variant = h[16].to_digit(16).unwrap_or(0) & 0x3 | 0x8;
    h[16] = std::char::from_digit(variant, 16).unwrap_or('8');
    let s: String = h.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

/// The calendar date of an RFC 5322 `Date:` header (`Tue, 14 Mar 2025 10:00:00 +0000`), as
/// written there: the day, month name and four-digit year.
pub fn header_date(text: &str) -> Option<(i32, u32, u32)> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        let lower = w.to_ascii_lowercase();
        let Some(month) = MONTHS.iter().position(|m| lower.starts_with(m)) else {
            continue;
        };
        let day: u32 = words.get(i.checked_sub(1)?)?.parse().ok()?;
        let year: i32 = words.get(i + 1)?.parse().ok()?;
        if (1..=31).contains(&day) && (1900..=9999).contains(&year) {
            return Some((year, month as u32 + 1, day));
        }
        return None;
    }
    None
}

/// The UTC calendar date of a time in ms since the epoch.
pub fn ms_date(ms: i64) -> (i32, u32, u32) {
    let days = ms.div_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + i64::from(m <= 2)) as i32, m as u32, d as u32)
}

/// The date at the start of an ISO 8601 / RFC 3339 time (`2025-03-14T…`).
pub fn iso_date(text: &str) -> Option<(i32, u32, u32)> {
    let y: i32 = text.get(0..4)?.parse().ok()?;
    let m: u32 = text.get(5..7)?.parse().ok()?;
    let d: u32 = text.get(8..10)?.parse().ok()?;
    (text.get(4..5) == Some("-")
        && text.get(7..8) == Some("-")
        && (1..=12).contains(&m)
        && (1..=31).contains(&d))
    .then_some((y, m, d))
}

/// A message's path: `eml/YYYY-MM-DD-<uuid>.eml`, dated by its `Date:` header, else by
/// `fallback` (an ISO time), else by `fallback_ms`.
pub fn eml_path(
    sha256: &str,
    date_header: Option<&str>,
    fallback: Option<&str>,
    fallback_ms: i64,
) -> String {
    let (y, m, d) = date_header
        .and_then(header_date)
        .or_else(|| fallback.and_then(iso_date))
        .unwrap_or_else(|| ms_date(fallback_ms));
    format!("eml/{y:04}-{m:02}-{d:02}-{}.eml", uuid_of(sha256))
}

/// RFC 3986 percent-encoding of everything but unreserved characters.
pub fn percent(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The headers of an exported object, beside the signature's and `content-md5`: its type, a
/// download name, its SHA-256, the source's time when it is plain ASCII, private and encrypted.
pub fn object_headers(
    content_type: &str,
    path: &str,
    sha256: &str,
    modified: Option<&str>,
) -> Vec<(String, String)> {
    let name = base_name(path);
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut out = vec![
        ("content-type".to_string(), content_type.to_string()),
        (
            "content-disposition".to_string(),
            format!(
                "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
                percent(name)
            ),
        ),
        ("x-amz-meta-sha256".to_string(), sha256.to_string()),
        ("x-amz-acl".to_string(), "private".to_string()),
        (
            "x-amz-server-side-encryption".to_string(),
            "AES256".to_string(),
        ),
    ];
    if let Some(m) = modified
        .filter(|m| !m.is_empty() && m.len() <= 64 && m.bytes().all(|b| b.is_ascii_graphic()))
    {
        out.push(("x-amz-meta-modified".to_string(), m.to_string()));
    }
    out
}

/// One original path of the index: a sighting, or a message.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexRow {
    /// Its object's path in the export; empty when it has none (an unpacked zip, a blob not
    /// named).
    pub backup_path: String,
    pub sha256: String,
    pub size: u64,
    pub content_type: String,
    /// The source account and bucket (`mail` for a received message).
    pub account: String,
    pub bucket: String,
    /// The source key, or for a message its `Message-ID`.
    pub original_path: String,
    /// The path inside the zip at `original_path`, for a member.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub member_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub modified: String,
    /// This original's name named the object; the others are its duplicates.
    pub primary: bool,
    /// `copied`, `missing`, `failed`, `unpacked` (a zip written as its members) or `named` (a
    /// dry run).
    pub state: String,
}

/// The CSV index's header line.
pub const CSV_HEADER: &str = "backup_path,sha256,size,content_type,original_account,original_bucket,original_path,member_path,modified,is_primary,state\n";

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

impl IndexRow {
    /// Its CSV line, ending in `\n`.
    pub fn csv(&self) -> String {
        let fields = [
            csv_field(&self.backup_path),
            self.sha256.clone(),
            self.size.to_string(),
            csv_field(&self.content_type),
            csv_field(&self.account),
            csv_field(&self.bucket),
            csv_field(&self.original_path),
            csv_field(&self.member_path),
            csv_field(&self.modified),
            if self.primary { "true" } else { "false" }.into(),
            self.state.clone(),
        ];
        format!("{}\n", fields.join(","))
    }

    /// Its JSON line, ending in `\n`.
    pub fn json(&self) -> String {
        format!("{}\n", serde_json::to_string(self).unwrap_or_default())
    }

    /// The state an index row shows for its sighting's `decision` and its object's `state` and
    /// `origin`, if it has an object: a zip written as its members is `unpacked`.
    pub fn shown_state(decision: &str, object_state: Option<&str>, origin: Option<&str>) -> String {
        match (decision, object_state, origin) {
            (_, _, Some("unpacked")) | ("not_kept", None, _) => "unpacked".into(),
            (_, Some(s), _) => s.into(),
            (_, None, _) => "not_exported".into(),
        }
    }
}

/// A `SHA256SUMS` line: `sha256sum -c` reads it.
pub fn sums_line(sha256: &str, path: &str) -> String {
    format!("{sha256}  {path}\n")
}

/// The index files, in the order they are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexFile {
    Csv,
    Jsonl,
    Sums,
}

impl IndexFile {
    pub fn path(self) -> &'static str {
        match self {
            IndexFile::Csv => "INDEX.csv",
            IndexFile::Jsonl => "INDEX.jsonl",
            IndexFile::Sums => "SHA256SUMS",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            IndexFile::Csv => "text/csv; charset=utf-8",
            IndexFile::Jsonl => "application/x-ndjson",
            IndexFile::Sums => "text/plain; charset=utf-8",
        }
    }

    /// The file after this one, none after the last.
    pub fn next(self) -> Option<Self> {
        match self {
            IndexFile::Csv => Some(IndexFile::Jsonl),
            IndexFile::Jsonl => Some(IndexFile::Sums),
            IndexFile::Sums => None,
        }
    }
}

/// Where the index's reading has got to: the sightings by id, then the messages by item id
/// (`Csv`, `Jsonl`), or the objects by `seq` (`Sums`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexCursor {
    /// Past the sightings, reading the messages.
    #[serde(default)]
    pub mail: bool,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub after_seq: i64,
    /// Nothing left to read.
    #[serde(default)]
    pub done: bool,
}

/// `README.txt` at the bucket's root.
pub fn readme(objects: u64, originals: u64) -> String {
    format!(
        "This bucket is a copy of a pigeon Data store, as plain files.

Files are grouped by type: pdf/, jpg/, docx/, mov/ and so on, by each file's own
extension (lower case; .jpeg is jpg/). A file with no extension whose type is known got
one added; the rest are in no-extension/. Zips were unpacked: their members are files
of their own, and a zip is here (under zip/) only when it could not be opened completely.
Mail is eml/YYYY-MM-DD-<uuid>.eml, dated by its Date: header.

Each distinct file is here once ({objects} files). When two different files had the same
name in the same folder, the later one's name ends in -<the first 8 hex digits of its
SHA-256>.

INDEX.csv and INDEX.jsonl list every original path ({originals} rows), with the file it
is now (backup_path): one file can have several original paths (is_primary marks the one
its name came from). A member of a zip shows the zip's path and member_path.

To check every file: sha256sum -c SHA256SUMS
"
    )
}

/// The store's export progress, in the Jobs audit: no object names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub generation: String,
    /// `naming`, `copying`, `indexing`, `finished`.
    pub phase: String,
    pub pages: u64,
    pub updated_ms: u64,
}

/// One folder's totals in a report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderCount {
    pub folder: String,
    pub objects: u64,
    pub bytes: u64,
}

/// A count and its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub objects: u64,
    pub bytes: u64,
}

/// An export's report, in the Jobs audit: counts only, never a name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    pub instance: String,
    pub generation: String,
    pub mode: String,
    pub finished_ms: u64,
    /// Objects to write (every distinct content but unpacked zips) and their bytes.
    pub objects: Tally,
    /// By origin: `file`, `member`, `zip_whole`, `mail`; and `unpacked` zips not written.
    pub by_origin: std::collections::BTreeMap<String, Tally>,
    /// By state: `named` (a dry run), `copied`, `missing`, `failed`, `skipped`.
    pub by_state: std::collections::BTreeMap<String, Tally>,
    /// The largest folders by bytes, at most 60.
    pub folders: Vec<FolderCount>,
    pub folder_count: u64,
    /// Names changed to be safe, or suffixed after a collision.
    pub renamed: u64,
    /// Names given an extension from their content type.
    pub ext_added: u64,
    /// Original paths the index lists.
    pub index_rows: u64,
    /// Failed copies by reason.
    pub failed_by_reason: std::collections::BTreeMap<String, u64>,
    /// For each reason, B2's own words for one of its files, redacted ([`redact_detail`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub failure_samples: std::collections::BTreeMap<String, String>,
    /// Whether the index files and README were written (a run, not a dry run).
    pub index_written: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

/// The Jobs audit prefix of an export run.
pub fn audit_prefix(instance: &str, generation: &str) -> String {
    format!("audit/v1/instances/{instance}/export/{generation}/")
}

pub fn progress_key(instance: &str, generation: &str) -> String {
    format!("{}progress.json", audit_prefix(instance, generation))
}

pub fn report_key(instance: &str, generation: &str) -> String {
    format!("{}report.json", audit_prefix(instance, generation))
}

/// One step of an export, as its queue message carries it (inside
/// `backup_inventory::Message::Export`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// A naming page: the stored blobs after `(after_ms, after)` in `(first_seen_ms, sha256)`
    /// order, then (`mail`) the messages after item id `after`.
    Name {
        #[serde(default)]
        mail: bool,
        #[serde(default)]
        after_ms: i64,
        #[serde(default)]
        after: String,
        page: u64,
    },
    /// A copy page. Without `lane`, it fans the copy out into [`COPY_LANES`] lanes, each
    /// starting after `after_seq` (an export's first copy step, or one queued by an earlier
    /// Worker); with it, one page of that lane: its objects after `after_seq` with
    /// `seq % COPY_LANES == lane` ([`lane_page`]).
    Copy {
        after_seq: i64,
        page: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<u32>,
    },
    /// One large object's copy, a few parts per delivery.
    Large(Box<Large>),
    /// One index file's next part; `waits` counts the checks for large copies still running.
    Index {
        file: IndexFile,
        cursor: IndexCursor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upload_id: Option<String>,
        #[serde(default)]
        etags: Vec<String>,
        #[serde(default)]
        waits: u32,
    },
    /// The README and the report.
    Finish,
    /// A finished run's retry page: the rows still to copy ([`SELECT_RETRY`]) after
    /// `after_seq`, on [`RETRY_LANE`]; the lane done, the index is written again.
    Retry { after_seq: i64, page: u64 },
}

/// A large object's copy so far: the upload, its parts' ETags and the SHA-256 state after them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Large {
    pub sha256: String,
    pub path: String,
    pub r2_key: String,
    pub size: u64,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Read from the backup's B2 copy, R2 no longer holding it.
    #[serde(default)]
    pub from_backup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_id: Option<String>,
    #[serde(default)]
    pub etags: Vec<String>,
    #[serde(default)]
    pub digest: crate::backup_digest::BackupDigest,
    /// Copied through B2's native API ([`native`]), the S3 path having been refused with a
    /// 403. Absent from older messages: those copy through S3.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native: bool,
    /// The native large file's ID, once `b2_start_large_file` gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// The SHA-1 of each native part uploaded, in order (`b2_finish_large_file`'s
    /// `partSha1Array`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_sha1s: Vec<String>,
    /// How often B2, still unavailable on a delivery's last attempt, sent it to wait
    /// [`DEFER_SECONDS`] and go on where it stood ([`LARGE_DEFERRALS`] at most).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deferrals: u32,
    /// Its chain in `export_large` ([`TOUCH_LARGE`]): a delivery of an older chain stops.
    /// Absent from messages queued before chains.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub chain: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A large copy B2 keeps refusing as unavailable waits this long ...
pub const DEFER_SECONDS: u32 = 900;
/// ... at most this many times (two hours) before it is marked failed for a retry.
pub const LARGE_DEFERRALS: u32 = 8;

impl Large {
    /// A large copy from its first part, on `chain`.
    pub fn fresh(
        sha256: &str,
        path: &str,
        r2_key: &str,
        size: u64,
        content_type: &str,
        modified: Option<String>,
        chain: u32,
    ) -> Self {
        Self {
            sha256: sha256.into(),
            path: path.into(),
            r2_key: r2_key.into(),
            size,
            content_type: content_type.into(),
            modified,
            from_backup: false,
            upload_id: None,
            etags: Vec::new(),
            digest: Default::default(),
            native: false,
            file_id: None,
            part_sha1s: Vec::new(),
            deferrals: 0,
            chain,
        }
    }

    /// The parts it has, counting from 0.
    pub fn parts(&self) -> u64 {
        self.size.div_ceil(PART_BYTES)
    }

    /// The parts uploaded so far, through the interface it copies by.
    pub fn parts_done(&self) -> usize {
        if self.native {
            self.part_sha1s.len()
        } else {
            self.etags.len()
        }
    }

    /// The next part's range `(offset, length)`, none once every part is up.
    pub fn next_range(&self) -> Option<(u64, u64)> {
        let offset = self.parts_done() as u64 * PART_BYTES;
        (offset < self.size).then(|| (offset, (self.size - offset).min(PART_BYTES)))
    }

    /// Starts the copy again from its first part through B2's native API, the S3 path having
    /// been refused: any S3 upload is forgotten (its caller aborts it first).
    pub fn go_native(&mut self) {
        self.native = true;
        self.upload_id = None;
        self.etags.clear();
        self.digest = Default::default();
        self.file_id = None;
        self.part_sha1s.clear();
    }
}

/// The decisions of a sighting whose blob is stored, and a zip line not kept (its members are).
pub const INDEXED_DECISIONS: &str = "('upload','duplicate','unchanged','not_kept')";

/// The naming page's blobs: stored blobs in `(first_seen_ms, sha256)` order.
pub const SELECT_BLOBS: &str = "SELECT sha256, size, mime, r2_key, first_seen_ms FROM index_blobs \
WHERE first_seen_ms > ?1 OR (first_seen_ms = ?1 AND sha256 > ?2) \
ORDER BY first_seen_ms, sha256 LIMIT ?3";

/// The messages: raw received mail, not its parts.
pub const SELECT_MAIL: &str = "SELECT i.item_id, i.sha256, i.size, i.first_seen, e.date \
FROM items i LEFT JOIN emails e ON e.item_id = i.item_id \
WHERE i.media_type = 'message/rfc822' AND i.parent_id IS NULL AND i.item_id > ?1 \
ORDER BY i.item_id LIMIT ?2";

/// The zips with members, filled once at the start of a naming pass.
pub const FILL_PARENTS: &str = "INSERT OR IGNORE INTO export_parents (sha256) \
SELECT DISTINCT parent_sha256 FROM index_sightings WHERE parent_sha256 IS NOT NULL";

/// Names a row. `OR IGNORE`: a content already named keeps its name.
pub const INSERT_OBJECT: &str = "INSERT OR IGNORE INTO export_objects (sha256, seq, path, \
path_key, folder, r2_key, size, content_type, origin, source_id, renamed, ext_added, modified, \
state, reason) VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM export_objects), ?2, ?3, ?4, \
?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL)";

/// A lane's next rows, in every state, so the same message always reads the same page: rows
/// after `?1` with `seq % ?3 = ?4`, at most `?2`. [`lane_page`] cuts them by bytes, and the
/// copy acts only on [`copy_wanted`] ones.
pub const SELECT_LANE: &str = "SELECT seq, sha256, path, r2_key, size, content_type, modified, \
state FROM export_objects WHERE seq > ?1 AND (seq % ?3) = ?4 ORDER BY seq LIMIT ?2";

/// Whether a row in `state` is to be copied: not yet copied, failed or missing (a new round or
/// a restart tries those again). A queued row's large copy is running; a skipped one is an
/// unpacked zip.
pub fn copy_wanted(state: &str) -> bool {
    matches!(state, state::NAMED | state::FAILED | state::MISSING)
}

/// How many of a lane's rows (`sizes`, in `seq` order) make its page: up to and including the
/// row that brings the small objects' bytes to [`COPY_PAGE_BYTES`]. Counted over every row,
/// whatever its state, so a page delivered again is the same page.
pub fn lane_page(sizes: &[u64]) -> usize {
    let mut bytes = 0;
    for (i, size) in sizes.iter().enumerate() {
        if *size <= SINGLE_MAX {
            bytes += size;
        }
        if bytes >= COPY_PAGE_BYTES {
            return i + 1;
        }
    }
    sizes.len()
}

/// Large copies (over [`SINGLE_MAX`]) running at once, across every lane: B2 answers more with
/// `503 SlowDown` and `429`, for them and the small copies beside them.
pub const LARGE_CONCURRENCY: i64 = 4;
/// A page that would start a large copy with none free waits this long, then tries again.
pub const LARGE_CAP_WAIT_SECONDS: u32 = 60;

/// How many of a page's rows (`(size, wanted)`, `wanted` when [`copy_wanted`]) it takes with
/// `free` large copies left to start: the rows before the large one that would pass the cap.
/// The large ones already queued are not wanted, so a page delivered again cuts at the same row.
pub fn large_cap(rows: &[(u64, bool)], free: i64) -> usize {
    let mut started = 0;
    for (i, (size, wanted)) in rows.iter().enumerate() {
        if *wanted && *size > SINGLE_MAX {
            if started >= free {
                return i;
            }
            started += 1;
        }
    }
    rows.len()
}

/// Make each lane's cursor, starting after `?2`, unless it is there already (a fan-out
/// delivered twice): answers the lane when it was made.
pub const FAN_OUT_LANE: &str = "INSERT OR IGNORE INTO export_lanes (lane, after_seq, done) \
VALUES (?1, ?2, 0) RETURNING lane";
/// Move lane `?1` from `?2` to `?3`, or find it at `?3` already (this page's earlier delivery
/// moved it): answers the lane when this delivery is to queue the next page. A copy of the
/// message that finds the lane elsewhere queues nothing, so a lane never forks.
pub const ADVANCE_LANE: &str = "UPDATE export_lanes SET after_seq = ?3 \
WHERE lane = ?1 AND done = 0 AND (after_seq = ?2 OR after_seq = ?3) RETURNING lane";
/// Lane `?1`, at `?2`, has nothing left: done.
pub const FINISH_LANE: &str =
    "UPDATE export_lanes SET done = 1 WHERE lane = ?1 AND after_seq = ?2 AND done = 0";
/// Claim the index, once every lane is done: answers a row to the one delivery that claims it.
pub const CLAIM_INDEX: &str = "INSERT OR IGNORE INTO export_lanes (lane, after_seq, done) \
SELECT -1, 0, 1 WHERE NOT EXISTS (SELECT 1 FROM export_lanes WHERE lane >= 0 AND done = 0) \
RETURNING lane";
/// A new run's lanes start afresh, and a large copy an earlier run left queued is copied again.
pub const RESET_LANES: &[&str] = &[
    "DELETE FROM export_lanes",
    "DELETE FROM export_failure_samples",
    "UPDATE export_objects SET state = 'named' WHERE state = 'queued'",
];

pub const SET_STATE: &str = "UPDATE export_objects SET state = ?2, reason = ?3 WHERE sha256 = ?1";

/// A failed row's reason: the failure's category, then the provider's HTTP status and error
/// code when it gave them, as `b2_refused:403:AccessDenied`. The code is a cleaned
/// [`crate::audit::FailureReason`] code, never a message, so it names no file.
pub fn failure_reason(reason: &crate::audit::FailureReason) -> String {
    let mut key = serde_json::to_value(reason.category)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "other".into());
    if let Some(status) = reason.status {
        key.push_str(&format!(":{status}"));
    }
    if let Some(code) = reason
        .code
        .as_deref()
        .and_then(crate::audit::FailureReason::clean_code)
    {
        key.push(':');
        key.push_str(&code);
    }
    key
}

/// The request of a copy that failed: the check before it, the single put, a multipart
/// part, the multipart completion, or the check after it.
pub mod stage {
    pub const CHECK: &str = "check";
    pub const PUT: &str = "put";
    pub const PART: &str = "part";
    pub const COMPLETE: &str = "complete";
    pub const VERIFY: &str = "verify";
}

/// The B2 interface a request went through: the S3-compatible one, or B2's own (native) one.
pub mod via {
    pub const S3: &str = "s3";
    pub const NATIVE: &str = "native";
}

/// The longest name, in bytes, that [`name_traits`] does not call `long`.
pub const LONG_NAME: usize = 150;

/// What kind of name a path's last segment is, never the name itself: `space`, `punct` (any
/// of `!'()*+,;=&@$[]#%`), `non_ascii`, `decomposed` (a combining mark, as macOS stores
/// accents, so not in Unicode NFC) and `long` (over [`LONG_NAME`] bytes), joined with `+` in
/// that order; `plain` when none applies.
pub fn name_traits(path: &str) -> String {
    use unicode_normalization::is_nfc;
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut traits: Vec<&str> = Vec::new();
    if name.contains(' ') {
        traits.push("space");
    }
    if name.chars().any(|c| "!'()*+,;=&@$[]#%".contains(c)) {
        traits.push("punct");
    }
    if !name.is_ascii() {
        traits.push("non_ascii");
    }
    if !is_nfc(name) {
        traits.push("decomposed");
    }
    if name.len() > LONG_NAME {
        traits.push("long");
    }
    if traits.is_empty() {
        "plain".into()
    } else {
        traits.join("+")
    }
}

/// A failed row's full reason: the [`stage`] and [`via`] of the request that failed, then
/// [`failure_reason`], then `|` and the [`name_traits`] of `path`, as
/// `check:s3:b2_refused:403:SignatureDoesNotMatch|space+decomposed`. It names no file.
pub fn failure_key(
    stage: &str,
    via: &str,
    reason: &crate::audit::FailureReason,
    path: &str,
) -> String {
    format!(
        "{stage}:{via}:{}|{}",
        failure_reason(reason),
        name_traits(path)
    )
}

/// A put B2 accepted whose object a `HEAD` then did not find.
pub const ABSENT_AFTER_PUT: &str = "b2_absent_after_put";

/// Large copies still running.
pub const COUNT_QUEUED: &str = "SELECT COUNT(*) AS n FROM export_objects WHERE state = 'queued'";

/// Large copies still running after the wait, counted as lost.
pub const LOSE_QUEUED: &str =
    "UPDATE export_objects SET state = 'failed', reason = 'lost' WHERE state = 'queued'";

/// The index's sightings, each with its object.
pub fn select_sightings() -> String {
    format!(
        "SELECT s.id, s.sha256, s.size, s.account, s.bucket, s.key, s.member_path, s.modified, \
s.decision, o.path, o.state, o.origin, o.content_type, o.source_id FROM index_sightings s \
LEFT JOIN export_objects o ON o.sha256 = s.sha256 \
WHERE s.decision IN {INDEXED_DECISIONS} AND s.id > ?1 ORDER BY s.id LIMIT ?2"
    )
}

/// The index's messages, each with its object.
///
/// The unary `+` keeps SQLite off `items_parent`: on `parent_id IS NULL` it would take every
/// top-level item and sort them all for each page. Without it, a page walks the primary key from
/// the cursor and stops at `?2` messages.
pub const SELECT_MAIL_ROWS: &str = "SELECT i.item_id, i.sha256, i.size, e.message_id, e.date, \
o.path, o.state FROM items i LEFT JOIN emails e ON e.item_id = i.item_id \
LEFT JOIN export_objects o ON o.sha256 = i.sha256 \
WHERE +i.media_type = 'message/rfc822' AND +i.parent_id IS NULL AND i.item_id > ?1 \
ORDER BY i.item_id LIMIT ?2";

/// `SHA256SUMS`'s rows: the objects written.
pub const SELECT_SUMS: &str = "SELECT seq, sha256, path FROM export_objects \
WHERE state = 'copied' AND seq > ?1 ORDER BY seq LIMIT ?2";

/// The report's aggregates.
pub const REPORT_BY_ORIGIN: &str = "SELECT origin AS k, COUNT(*) AS n, COALESCE(SUM(size), 0) AS b FROM export_objects GROUP BY origin";
pub const REPORT_BY_STATE: &str = "SELECT state AS k, COUNT(*) AS n, COALESCE(SUM(size), 0) AS b FROM export_objects GROUP BY state";
pub const REPORT_FOLDERS: &str = "SELECT folder AS k, COUNT(*) AS n, COALESCE(SUM(size), 0) AS b \
FROM export_objects WHERE origin != 'unpacked' GROUP BY folder ORDER BY b DESC";
pub const REPORT_FLAGS: &str = "SELECT COALESCE(SUM(renamed), 0) AS renamed, \
COALESCE(SUM(ext_added), 0) AS ext_added FROM export_objects";
pub const REPORT_REASONS: &str = "SELECT COALESCE(reason, 'unknown') AS k, COUNT(*) AS n \
FROM export_objects WHERE state = 'failed' GROUP BY reason";

/// The index's row count: sightings and messages.
pub fn count_index_rows() -> String {
    format!(
        "SELECT (SELECT COUNT(*) FROM index_sightings WHERE decision IN {INDEXED_DECISIONS}) + \
(SELECT COUNT(*) FROM items WHERE media_type = 'message/rfc822' AND parent_id IS NULL) AS n"
    )
}

/// A sighting as the naming page reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub id: String,
    pub sha256: String,
    pub key: String,
    pub member_path: Option<String>,
    pub modified: Option<String>,
    pub decision: String,
    pub flags: String,
    pub seen_ms: i64,
}

/// The sightings of a naming page's blobs (bind the SHA-256s at `?1` … `?n`).
pub fn select_page_sightings(n: usize) -> String {
    let marks: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    format!(
        "SELECT id, sha256, key, member_path, modified, decision, flags, seen_ms FROM \
index_sightings WHERE sha256 IN ({}) AND decision IN {INDEXED_DECISIONS} \
ORDER BY seen_ms, id",
        marks.join(",")
    )
}

/// Which of the page's SHA-256s are zips with members (bind at `?1` … `?n`).
pub fn select_parents(n: usize) -> String {
    let marks: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    format!(
        "SELECT sha256 FROM export_parents WHERE sha256 IN ({})",
        marks.join(",")
    )
}

/// Which of these path keys are taken (bind at `?1` … `?n`).
pub fn select_taken(n: usize) -> String {
    let marks: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    format!(
        "SELECT path_key FROM export_objects WHERE path_key IN ({})",
        marks.join(",")
    )
}

/// Which of these contents are named already (bind at `?1` … `?n`).
pub fn select_named(n: usize) -> String {
    let marks: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    format!(
        "SELECT sha256 FROM export_objects WHERE sha256 IN ({})",
        marks.join(",")
    )
}

/// A blob to name, with its sightings in `(seen_ms, id)` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub sha256: String,
    pub size: u64,
    pub mime: String,
    pub r2_key: String,
    pub first_seen_ms: i64,
    pub sightings: Vec<Sighting>,
    /// It is a zip whose members the index holds.
    pub has_members: bool,
}

/// A row to insert into `export_objects`, before its path is checked against the taken ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub sha256: String,
    /// The plain path: its folder and name.
    pub path: String,
    pub folder: String,
    pub r2_key: String,
    pub size: u64,
    pub content_type: String,
    pub origin: Origin,
    pub source_id: Option<String>,
    pub renamed: bool,
    pub ext_added: bool,
    pub modified: Option<String>,
    /// The path's name is fixed by content (mail): it cannot collide but with itself.
    pub fixed: bool,
}

impl Named {
    pub fn state(&self) -> &'static str {
        if self.origin == Origin::Unpacked {
            state::SKIPPED
        } else {
            state::NAMED
        }
    }

    /// The path key it is stored under: `unpacked:<sha>` for an unpacked zip (it has no path).
    pub fn key_for(&self, path: &str) -> String {
        if self.origin == Origin::Unpacked {
            format!("unpacked:{}", self.sha256)
        } else {
            path_key(path)
        }
    }
}

/// How a blob is named: by its first sighting (`(seen_ms, id)` order; a top-level one's key,
/// a member's path in its zip), typed by its own extension or its content type; a message
/// (`message/rfc822` or `.eml`) by date and UUID. A zip with members is unpacked or written
/// whole ([`zip_origin`]).
pub fn name_blob(blob: &Blob) -> Named {
    let first = blob.sightings.first();
    let raw = first
        .map(|s| match &s.member_path {
            Some(m) if !m.is_empty() => base_name(m).to_string(),
            _ => base_name(&s.key).to_string(),
        })
        .unwrap_or_default();
    let (safe, renamed) = sanitize(&raw);
    let t = typed(&safe, &blob.mime);
    let modified = first.and_then(|s| s.modified.clone());
    let member = first.is_some_and(|s| s.member_path.as_deref().is_some_and(|m| !m.is_empty()));
    let any_incomplete = blob
        .sightings
        .iter()
        .any(|s| s.member_path.as_deref().unwrap_or_default().is_empty() && incomplete(&s.flags));
    let zip = zip_origin(&t.folder, blob.has_members, any_incomplete);
    if t.folder == "eml" {
        return Named {
            sha256: blob.sha256.clone(),
            path: eml_path(&blob.sha256, None, modified.as_deref(), blob.first_seen_ms),
            folder: "eml".into(),
            r2_key: blob.r2_key.clone(),
            size: blob.size,
            content_type: "message/rfc822".into(),
            origin: if member { Origin::Member } else { Origin::File },
            source_id: first.map(|s| s.id.clone()),
            renamed: false,
            ext_added: t.ext_added,
            modified,
            fixed: true,
        };
    }
    Named {
        sha256: blob.sha256.clone(),
        path: path(&t.folder, &t.name),
        folder: t.folder,
        r2_key: blob.r2_key.clone(),
        size: blob.size,
        content_type: t.content_type,
        origin: zip.unwrap_or(if member { Origin::Member } else { Origin::File }),
        source_id: first.map(|s| s.id.clone()),
        renamed,
        ext_added: t.ext_added,
        modified,
        fixed: false,
    }
}

/// A received message, named.
pub fn name_mail(
    sha256: &str,
    size: u64,
    date_header: Option<&str>,
    first_seen: Option<&str>,
) -> Named {
    Named {
        sha256: sha256.into(),
        path: eml_path(sha256, date_header, first_seen, 0),
        folder: "eml".into(),
        r2_key: crate::blob_key(sha256),
        size,
        content_type: "message/rfc822".into(),
        origin: Origin::Mail,
        source_id: None,
        renamed: false,
        ext_added: false,
        modified: None,
        fixed: true,
    }
}

/// The paths of a page's rows once each is checked: a row keeps its plain path unless an
/// earlier row (`taken`, the keys already stored, then the page's own rows in order) holds its
/// key; then it gets [`collision_path`] (`-<sha8>`, else `-<sha16>`). Answers each row's path,
/// and whether it was suffixed.
pub fn settle(rows: &[Named], taken: &std::collections::BTreeSet<String>) -> Vec<(String, bool)> {
    let mut used = taken.clone();
    rows.iter()
        .map(|row| {
            if row.origin == Origin::Unpacked {
                return (String::new(), false);
            }
            let plain = row.path.clone();
            if row.fixed || !used.contains(&path_key(&plain)) {
                used.insert(path_key(&plain));
                return (plain, false);
            }
            let name = base_name(&plain).to_string();
            for wide in [false, true] {
                let p = collision_path(&row.folder, &name, &row.sha256, wide);
                if !used.contains(&path_key(&p)) {
                    used.insert(path_key(&p));
                    return (p, true);
                }
            }
            let p = format!("{}/{}", row.folder, row.sha256);
            used.insert(path_key(&p));
            (p, true)
        })
        .collect()
}

/// The candidate path keys a page must check against the stored ones: each row's plain path
/// and both collision paths.
pub fn candidate_keys(rows: &[Named]) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    for row in rows.iter().filter(|r| r.origin != Origin::Unpacked) {
        out.insert(path_key(&row.path));
        if !row.fixed {
            let name = base_name(&row.path).to_string();
            for wide in [false, true] {
                out.insert(path_key(&collision_path(
                    &row.folder,
                    &name,
                    &row.sha256,
                    wide,
                )));
            }
        }
    }
    out.into_iter().collect()
}
