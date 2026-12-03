//! Deleting the stored copy of an archive a run proved redundant
//! (docs/plans/data-delete-archives.md): the evidence projection the Data Worker keeps of each
//! manifest part, the rule that decides from it, and the deletion's statements.
//!
//! An archive blob is eligible only when one finished, succeeded, live run with `keep_archives`
//! false recorded it `not_kept` because it extracted it completely (its `extracted` marker,
//! [`crate::manifest::Extracted`]): every direct member recorded and held, every held
//! member's blob still indexed, each nested archive proven the same way, and no sighting of the
//! blob outside that run's own `not_kept` lines. The deletion removes the `index_blobs` row and a
//! tombstone fences it in one D1 batch, then the R2 object goes, then the tombstone is closed:
//! each step is idempotent, so a run that stopped part way resumes.
//!
//! Pure but for [`Store`], which the Data Worker implements over D1 and R2 and the smoke suite
//! over SQLite and a map. Rows carry hashes, counts and decisions only: never a path or a name.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use crate::archive::Flag;
use crate::decide::Verdict;
use crate::index::Statement;
use crate::manifest::{Checkpoint, JobSpec, ManifestLine, Report, RunState, Status};
use crate::metrics::Kind;

/// The historical main D1 migration that created evidence and deletion state together.
pub const MIGRATION: &str = "0010_archive_delete";
/// The main D1 migration that keeps fences and records required to resume deletion.
pub const STATE_MIGRATION: &str = "0011_archive_delete_state";
/// The catalog D1 migration that holds the rebuildable evidence projection.
pub const EVIDENCE_MIGRATION: &str = "0003_archive_delete_evidence";
/// The signed path on the Data Worker.
pub const PATH: &str = "/data/archive-delete";
/// The approval kind of a deletion plan.
pub const KIND: &str = "data_archive_delete";
/// The review tool, which also asks for the owner's approval of what it finds eligible.
pub const PLAN_TOOL: &str = "data_archive_delete_plan";
/// The tool an approved plan runs.
pub const APPLY_TOOL: &str = "data_archive_delete_apply";
pub const MAX_REQUEST: usize = 16 * 1024;
pub const MAX_RESPONSE: usize = 640 * 1024;
/// Blobs in one review page and in one plan, at most.
pub const MAX_ITEMS: usize = 25;
/// A review page by default.
pub const DEFAULT_LIMIT: usize = 10;
/// Nested archives read for one candidate, at most.
pub const MAX_NESTED: usize = 64;
/// Nesting levels below a candidate, at most.
pub const MAX_DEPTH: usize = 8;
/// Sightings one candidate may have, at most.
pub const MAX_SIGHTINGS: usize = 64;
/// Manifest parts one `project` call reads, at most.
pub const PROJECT_PARTS: u64 = 2;
/// Rows per projection statement (one JSON parameter each).
const CHUNK: usize = 200;
/// The media type of the only archives the runner opens.
pub const ZIP: &str = "application/zip";

/// The migration's statements, separated by `;`.
pub const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS archive_delete_parts (
  run TEXT NOT NULL,
  part INTEGER NOT NULL,
  lines INTEGER NOT NULL,
  invalid INTEGER NOT NULL,
  PRIMARY KEY (run, part)
);
CREATE TABLE IF NOT EXISTS archive_delete_archives (
  run TEXT NOT NULL,
  sighting TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  depth INTEGER NOT NULL,
  verdict TEXT NOT NULL,
  reason TEXT NOT NULL,
  kind TEXT NOT NULL,
  flags TEXT NOT NULL,
  members INTEGER,
  member_bytes INTEGER,
  reopened INTEGER NOT NULL,
  part INTEGER NOT NULL,
  line INTEGER NOT NULL,
  PRIMARY KEY (run, sighting)
);
CREATE INDEX IF NOT EXISTS archive_delete_archives_sha ON archive_delete_archives (run, sha256);
CREATE TABLE IF NOT EXISTS archive_delete_members (
  run TEXT NOT NULL,
  parent_sha256 TEXT NOT NULL,
  sighting TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  class INTEGER NOT NULL,
  size INTEGER NOT NULL,
  part INTEGER NOT NULL,
  line INTEGER NOT NULL,
  PRIMARY KEY (run, parent_sha256, sighting)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS archive_deletions (
  sha256 TEXT NOT NULL,
  approval TEXT NOT NULL,
  run TEXT NOT NULL,
  r2_key TEXT NOT NULL,
  size INTEGER NOT NULL,
  evidence TEXT NOT NULL,
  state TEXT NOT NULL,
  started_ms INTEGER NOT NULL,
  finished_ms INTEGER,
  PRIMARY KEY (sha256, approval)
);
CREATE TABLE IF NOT EXISTS archive_delete_jobs (
  approval TEXT PRIMARY KEY,
  instance TEXT NOT NULL,
  run TEXT NOT NULL,
  items TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS archive_delete_audit (
  approval TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  step TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  detail TEXT NOT NULL,
  PRIMARY KEY (approval, sha256, step)
)";

/// The rebuildable projection in the catalog D1.
pub const EVIDENCE_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS archive_delete_parts (
  run TEXT NOT NULL,
  part INTEGER NOT NULL,
  lines INTEGER NOT NULL,
  invalid INTEGER NOT NULL,
  discovered INTEGER NOT NULL,
  projected INTEGER NOT NULL,
  PRIMARY KEY (run, part)
);
CREATE TABLE IF NOT EXISTS archive_delete_archives (
  run TEXT NOT NULL,
  sighting TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  depth INTEGER NOT NULL,
  verdict TEXT NOT NULL,
  reason TEXT NOT NULL,
  kind TEXT NOT NULL,
  flags TEXT NOT NULL,
  members INTEGER,
  member_bytes INTEGER,
  reopened INTEGER NOT NULL,
  part INTEGER NOT NULL,
  line INTEGER NOT NULL,
  PRIMARY KEY (run, sighting)
);
CREATE INDEX IF NOT EXISTS archive_delete_archives_sha ON archive_delete_archives (run, sha256);
CREATE TABLE IF NOT EXISTS archive_delete_members (
  run TEXT NOT NULL,
  parent_sha256 TEXT NOT NULL,
  sighting TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  class INTEGER NOT NULL,
  size INTEGER NOT NULL,
  part INTEGER NOT NULL,
  line INTEGER NOT NULL,
  PRIMARY KEY (run, parent_sha256, sighting)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS archive_delete_members_held_sha ON archive_delete_members
(run, parent_sha256, sha256) WHERE class = 2";

/// The deletion journal in the main D1, alongside the index fence.
pub const STATE_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS archive_deletions (
  sha256 TEXT NOT NULL,
  approval TEXT NOT NULL,
  run TEXT NOT NULL,
  r2_key TEXT NOT NULL,
  size INTEGER NOT NULL,
  evidence TEXT NOT NULL,
  state TEXT NOT NULL,
  started_ms INTEGER NOT NULL,
  finished_ms INTEGER,
  PRIMARY KEY (sha256, approval)
);
CREATE TABLE IF NOT EXISTS archive_delete_jobs (
  approval TEXT PRIMARY KEY,
  instance TEXT NOT NULL,
  run TEXT NOT NULL,
  items TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS archive_delete_audit (
  approval TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  step TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  detail TEXT NOT NULL,
  PRIMARY KEY (approval, sha256, step)
)";

fn statement(sql: &str, params: Vec<Value>) -> Statement {
    Statement {
        sql: sql.into(),
        params,
    }
}

fn name<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

/// Whether `s` is 64 lowercase hex.
pub fn sha256(s: &str) -> bool {
    crate::browse_call::sha256(s)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---- the signed request ----

/// What Core asks the Data Worker.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// Read-only: the eligible blobs of a run, each with its evidence, and the refused ones.
    Review,
    /// Rebuild the evidence projection of a run's parts from its immutable manifest, a few parts
    /// a call: derived rows only.
    Project,
    /// Delete the approved blobs.
    Apply,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub instance: String,
    pub op: Op,
    pub arguments: Value,
}

impl Request {
    pub fn valid_for(&self, instance: &str) -> bool {
        !instance.is_empty() && self.instance == instance
    }
}

/// `review`'s arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub run: String,
    /// These blobs only; else the run's candidates after `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256s: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl Review {
    pub fn valid(&self) -> bool {
        crate::container_job::valid_run(&self.run)
            && self.cursor.as_deref().is_none_or(sha256)
            && self.limit.is_none_or(|n| (1..=MAX_ITEMS).contains(&n))
            && self.sha256s.as_ref().is_none_or(|list| {
                (1..=MAX_ITEMS).contains(&list.len())
                    && list.iter().all(|s| sha256(s))
                    && self.cursor.is_none()
            })
    }
}

/// `project`'s arguments: the cursor returned by the previous rebuild call, or zero to start.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub run: String,
    #[serde(default)]
    pub part: u64,
}

/// One blob of a plan: what the owner approves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub sha256: String,
    pub size: u64,
    pub evidence_digest: String,
}

/// `apply`'s arguments.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    pub approval: String,
    pub run: String,
    pub items: Vec<Item>,
}

/// Whether `items` is a plan's list: 1 to [`MAX_ITEMS`] blobs, sorted by SHA-256, each once.
pub fn valid_items(items: &[Item]) -> bool {
    (1..=MAX_ITEMS).contains(&items.len())
        && items
            .iter()
            .all(|i| sha256(&i.sha256) && sha256(&i.evidence_digest))
        && items.windows(2).all(|w| w[0].sha256 < w[1].sha256)
}

impl Apply {
    pub fn valid(&self) -> bool {
        crate::container_job::valid_run(&self.run)
            && !self.approval.is_empty()
            && self.approval.len() <= 64
            && self
                .approval
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && valid_items(&self.items)
    }
}

/// What the owner approves: the instance, the run whose evidence it is, and the exact blobs
/// with their sizes and evidence digests. Its digest (`pigeon_core::approval::payload_digest`
/// with [`KIND`] and the instance) is what the approval binds.
pub fn approval_payload(instance: &str, run: &str, items: &[Item]) -> Value {
    json!({ "instance": instance, "run": run, "items": items })
}

/// The items of an approval's payload, when it is one of [`approval_payload`]'s.
pub fn payload_items(payload: &Value) -> Option<(String, String, Vec<Item>)> {
    let instance = payload["instance"].as_str()?.to_string();
    let run = payload["run"].as_str()?.to_string();
    let items: Vec<Item> = serde_json::from_value(payload["items"].clone()).ok()?;
    (payload.as_object()?.len() == 3 && valid_items(&items)).then_some((instance, run, items))
}

// ---- the projection ----

/// A member's class: 2 held (stored or already held), 1 an archive not kept (proven on its
/// own), 0 anything else.
pub fn member_class(l: &ManifestLine) -> u8 {
    // Flags that say a member's bytes were not captured whole. A member zip kept whole (even
    // one flagged `not_opened`, `bomb_suspect` or `depth_limit`) is held: its bytes are stored.
    const LOST: [Flag; 5] = [
        Flag::Encrypted,
        Flag::CrcMismatch,
        Flag::MemberTooLarge,
        Flag::TooLarge,
        Flag::Transformed,
    ];
    if l.sha256.is_empty() || l.flags.iter().any(|f| LOST.contains(f)) {
        return 0;
    }
    match l.verdict {
        Verdict::Upload | Verdict::Duplicate | Verdict::Unchanged => 2,
        Verdict::NotKept => 1,
        _ => 0,
    }
}

/// Whether a line is an archive's own, for the projection.
fn archive_line(l: &ManifestLine) -> bool {
    !l.sha256.is_empty() && (l.kind == Kind::Archive || l.verdict == Verdict::NotKept)
}

/// Rebuild first discovers archive markers across the complete manifest, then projects members.
/// Live indexing can project members whose markers are already available. A review that lacks
/// earlier member rows can use a rebuild to fill them in.
#[derive(Clone, Copy)]
pub enum Projection {
    Discover,
    Members,
    Live,
}

/// The statements that project a manifest part. Latest sightings win by part and line, so
/// repeated parts and deliveries arriving out of order are safe to apply.
pub fn project_part(
    run: &str,
    part: u64,
    lines: &[ManifestLine],
    invalid: usize,
    mode: Projection,
) -> Vec<Statement> {
    let mut archives = Vec::new();
    let mut members = Vec::new();
    for (n, l) in lines.iter().enumerate() {
        if !matches!(mode, Projection::Members) && archive_line(l) {
            let flags: Vec<String> = l.flags.iter().map(name).collect();
            archives.push(json!({
                "s": l.id, "h": l.sha256, "d": l.member.as_ref().map_or(0, |m| m.depth),
                "v": name(&l.verdict), "r": name(&l.reason), "k": name(&l.kind),
                "f": flags.join(","), "e": l.extracted.as_ref().map(|x| x.members),
                "m": l.extracted.as_ref().map(|x| x.member_bytes),
                "o": l.extracted.as_ref().is_some_and(|x| x.reopened), "l": n,
            }));
        }
        if !matches!(mode, Projection::Discover)
            && let Some(m) = &l.member
        {
            members.push(json!({
                "p": m.parent_sha256, "s": l.id, "h": l.sha256, "c": member_class(l),
                "z": l.size, "l": n,
            }));
        }
    }
    let mut out = Vec::new();
    for chunk in archives.chunks(CHUNK) {
        out.push(statement(
            "INSERT INTO archive_delete_archives \
(run, sighting, sha256, depth, verdict, reason, kind, flags, members, member_bytes, reopened, part, line) \
SELECT ?1, json_extract(value, '$.s'), json_extract(value, '$.h'), json_extract(value, '$.d'), \
json_extract(value, '$.v'), json_extract(value, '$.r'), json_extract(value, '$.k'), \
json_extract(value, '$.f'), json_extract(value, '$.e'), json_extract(value, '$.m'), \
json_extract(value, '$.o'), ?2, \
json_extract(value, '$.l') FROM json_each(?3) WHERE TRUE \
ON CONFLICT (run, sighting) DO UPDATE SET sha256 = excluded.sha256, depth = excluded.depth, \
verdict = excluded.verdict, reason = excluded.reason, kind = excluded.kind, flags = excluded.flags, \
members = excluded.members, member_bytes = excluded.member_bytes, reopened = excluded.reopened, \
part = excluded.part, line = excluded.line \
WHERE excluded.part > archive_delete_archives.part OR (excluded.part = archive_delete_archives.part \
AND excluded.line >= archive_delete_archives.line)",
            vec![json!(run), json!(part), json!(Value::Array(chunk.to_vec()).to_string())],
        ));
    }
    for chunk in members.chunks(CHUNK) {
        out.push(statement(
            "INSERT INTO archive_delete_members (run, parent_sha256, sighting, sha256, class, size, part, line) \
SELECT ?1, json_extract(value, '$.p'), json_extract(value, '$.s'), json_extract(value, '$.h'), \
json_extract(value, '$.c'), json_extract(value, '$.z'), ?2, json_extract(value, '$.l') \
FROM json_each(?3) \
WHERE EXISTS (SELECT 1 FROM archive_delete_archives a WHERE a.run = ?1 \
AND a.sha256 = json_extract(value, '$.p') AND a.verdict = 'not_kept' \
AND a.reason = 'extracted' AND a.members > 0) \
ON CONFLICT (run, parent_sha256, sighting) DO UPDATE SET sha256 = excluded.sha256, \
class = excluded.class, size = excluded.size, part = excluded.part, line = excluded.line \
WHERE excluded.part > archive_delete_members.part OR (excluded.part = archive_delete_members.part \
AND excluded.line >= archive_delete_members.line)",
            vec![json!(run), json!(part), json!(Value::Array(chunk.to_vec()).to_string())],
        ));
    }
    out.push(statement(
        "INSERT INTO archive_delete_parts (run, part, lines, invalid, discovered, projected) \
VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (run, part) DO UPDATE SET \
lines = excluded.lines, invalid = excluded.invalid, \
discovered = MAX(archive_delete_parts.discovered, excluded.discovered), \
projected = MAX(archive_delete_parts.projected, excluded.projected)",
        vec![
            json!(run),
            json!(part),
            json!(lines.len() + invalid),
            json!(invalid),
            json!(u8::from(matches!(mode, Projection::Discover))),
            json!(u8::from(!matches!(mode, Projection::Discover))),
        ],
    ));
    out
}

/// Whether a run's parts are projected at all: a live run that does not keep archives.
pub fn projects(job: &JobSpec) -> bool {
    !job.dry_run && !job.keep_archives
}

/// The statement appended to every indexed part once [`MIGRATION`] is applied: an index row
/// for a blob being deleted, or one recorded from a line older than its deletion, goes again.
/// A run that read the object between the index row's removal and the R2 delete records a
/// `duplicate` that no longer holds; an upload after the delete is newer and stays.
pub fn fence() -> Statement {
    statement(
        "DELETE FROM index_blobs WHERE EXISTS (SELECT 1 FROM archive_deletions d \
WHERE d.sha256 = index_blobs.sha256 AND (d.state = 'deleting' OR d.finished_ms >= index_blobs.first_seen_ms))",
        Vec::new(),
    )
}

// ---- the facts ----

fn int(row: &Value, key: &str) -> u64 {
    row[key]
        .as_u64()
        .or_else(|| row[key].as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .unwrap_or(0)
}

fn opt_int(row: &Value, key: &str) -> Option<u64> {
    (!row[key].is_null()).then(|| int(row, key))
}

fn text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_string()
}

/// Why a run, or one of its blobs, is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub reason: &'static str,
    pub detail: String,
}

fn refuse(reason: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal {
        reason,
        detail: detail.into(),
    }
}

/// What is read of a run: its control objects and the projection's coverage of its parts.
#[derive(Debug, Clone, Default)]
pub struct RunFacts {
    /// The Data Worker's instance.
    pub instance: String,
    pub run: String,
    pub job: Option<JobSpec>,
    pub status: Option<Status>,
    pub report: Option<Report>,
    pub checkpoint: Option<Checkpoint>,
    /// Parts below the checkpoint's `seq` the projection holds, and their unreadable lines.
    pub projected: u64,
    pub invalid: u64,
}

/// Counts discovery coverage before a rebuild proceeds to its member pass.
pub fn discovered_parts(run: &str, seq: u64) -> Statement {
    statement(
        "SELECT COUNT(*) AS discovered FROM archive_delete_parts \
WHERE run = ? AND part < ? AND discovered = 1",
        vec![json!(run), json!(seq)],
    )
}

/// The statement that counts a run's projected parts below `seq`.
pub fn projected_parts(run: &str, seq: u64) -> Statement {
    statement(
        "SELECT COUNT(*) AS parts, COALESCE(SUM(invalid), 0) AS invalid \
FROM archive_delete_parts WHERE run = ? AND part < ? AND projected = 1",
        vec![json!(run), json!(seq)],
    )
}

/// Reads `projected` and `invalid` from [`projected_parts`]' row.
pub fn with_projection(mut facts: RunFacts, rows: &[Value]) -> RunFacts {
    if let Some(row) = rows.first() {
        facts.projected = int(row, "parts");
        facts.invalid = int(row, "invalid");
    }
    facts
}

/// The run's part of the evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunEvidence {
    pub run: String,
    /// Its manifest parts, each projected.
    pub parts: u64,
}

/// The run rule: a live run of this instance that does not keep archives, finished `done`
/// with its report, whose every manifest part (per its checkpoint) is projected, no line
/// unreadable.
pub fn judge_run(f: &RunFacts) -> Result<RunEvidence, Refusal> {
    let Some(job) = f
        .job
        .as_ref()
        .filter(|j| j.run == f.run && j.instance == f.instance)
    else {
        return Err(refuse(
            "run_not_found",
            "No ingest run of this instance has that id.",
        ));
    };
    if job.dry_run {
        return Err(refuse("dry_run", "A dry run stores and proves nothing."));
    }
    if job.keep_archives {
        return Err(refuse(
            "keeps_archives",
            "The run kept archives whole (keep_archives true), so it proves none redundant.",
        ));
    }
    let Some(status) = f.status.as_ref().filter(|s| s.run == f.run) else {
        return Err(refuse("not_finished", "The run has no status."));
    };
    match status.state {
        RunState::Done => {}
        RunState::Failed | RunState::Stopped => {
            return Err(refuse(
                "not_succeeded",
                "The run did not finish done; continue it to completion first.",
            ));
        }
        _ => return Err(refuse("not_finished", "The run is still running.")),
    }
    let Some(report) = f.report.as_ref().filter(|r| r.run == f.run) else {
        return Err(refuse("not_finished", "The run has no report yet."));
    };
    if report.state != RunState::Done || report.dry_run || report.budget_spent {
        return Err(refuse(
            "not_succeeded",
            "The run's report is not a done run's.",
        ));
    }
    let Some(checkpoint) = f.checkpoint.as_ref() else {
        return Err(refuse("no_checkpoint", "The run has no checkpoint."));
    };
    if checkpoint.inside.is_some() {
        return Err(refuse(
            "not_finished",
            "The run's checkpoint stopped inside an object.",
        ));
    }
    let parts = checkpoint.seq;
    if parts == 0 {
        return Err(refuse("no_manifest", "The run wrote no manifest."));
    }
    if f.projected < parts {
        return Err(refuse(
            "evidence_incomplete",
            format!(
                "{} of {parts} manifest parts are projected; rebuild the evidence \
                 (rebuild_evidence) and review again.",
                f.projected
            ),
        ));
    }
    if f.invalid > 0 {
        return Err(refuse(
            "evidence_incomplete",
            format!("{} manifest lines could not be read.", f.invalid),
        ));
    }
    Ok(RunEvidence {
        run: f.run.clone(),
        parts,
    })
}

/// The index row of a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedBlob {
    pub size: u64,
    pub mime: String,
    pub kind: String,
    pub r2_key: String,
    pub blake3: String,
}

/// One projected line of an archive in the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveLine {
    pub sighting: String,
    pub verdict: String,
    pub reason: String,
    pub flags: String,
    /// The line's `extracted` marker: its direct members and their bytes, and whether it
    /// was re-opened after an earlier run stored it whole.
    pub members: Option<u64>,
    pub member_bytes: Option<u64>,
    pub reopened: bool,
}

/// The run's members of one archive: distinct sightings by class, and held members whose
/// blob the index no longer holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Members {
    pub total: u64,
    /// Their sizes, added up.
    pub bytes: u64,
    pub held: u64,
    pub nested: u64,
    pub bad: u64,
    pub unstored: u64,
}

/// What the run recorded of one archive, by its SHA-256.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveFacts {
    pub lines: Vec<ArchiveLine>,
    pub members: Members,
    /// The distinct SHA-256 of its members recorded `not_kept`.
    pub nested: Vec<String>,
}

/// What is read of one candidate blob.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobFacts {
    pub sha256: String,
    pub blob: Option<IndexedBlob>,
    /// Its deletion records: approval and state.
    pub deletions: Vec<(String, String)>,
    /// It and its nested archives, by SHA-256; nested ones beyond [`MAX_NESTED`] are not read.
    pub archives: BTreeMap<String, ArchiveFacts>,
    pub nested_unread: bool,
    /// Its sightings in the index, and those the run's `not_kept` or twin lines account for.
    pub sightings: u64,
    pub covered: u64,
    /// Record rows (`items`) naming it, and transform links from it.
    pub records: u64,
    pub transforms: u64,
}

/// The evidence one blob is deleted on. Its digest is what the owner approves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evidence {
    pub run: String,
    pub sha256: String,
    pub size: u64,
    pub r2_key: String,
    pub mime: String,
    pub blake3: String,
    /// The run's manifest parts, all projected.
    pub parts: u64,
    /// The run's sighting ids for the blob, sorted: they cover every indexed sighting.
    pub sightings: Vec<String>,
    /// The run's `extracted` marker, which the projected members match: its direct members,
    /// their bytes, and whether the run re-opened a zip an earlier run stored whole.
    pub members: u64,
    pub member_bytes: u64,
    pub reopened: bool,
    /// Its nested archives not kept, each proven the same way, sorted.
    pub nested: Vec<String>,
}

/// The SHA-256 of an evidence's JSON (its fields in declaration order).
pub fn evidence_digest(e: &Evidence) -> String {
    hex(&Sha256::digest(
        serde_json::to_string(e).unwrap_or_default().as_bytes(),
    ))
}

/// Flags allowed on an extracted line or a twin.
fn harmless(flag: &str) -> bool {
    matches!(flag, "" | "unsafe_path" | "symlink")
}

/// A same-bytes copy the run did not extract, with only harmless flags.
fn is_twin(l: &ArchiveLine) -> bool {
    matches!(l.verdict.as_str(), "unchanged" | "duplicate")
        && matches!(l.reason.as_str(), "same_source" | "in_r2" | "seen_in_run")
        && l.flags.split(',').all(harmless)
}

/// Every line of `sha` says `not_kept` or is a twin. At least one `not_kept` line has an
/// `extracted` marker (`members` > 0). The projected members match its count and bytes,
/// none are lost, each held one is still indexed, and each nested one is proven the same way.
/// Answers `(members, member_bytes, reopened, nested)`.
fn judge_archive(
    facts: &BlobFacts,
    sha: &str,
    depth: usize,
) -> Result<(u64, u64, bool, Vec<String>), Refusal> {
    let Some(a) = facts.archives.get(sha) else {
        return Err(refuse(
            "too_many_nested",
            "Too many nested archives to read.",
        ));
    };
    let lines = &a.lines;
    if lines.is_empty() {
        return Err(refuse(
            "not_extracted_in_run",
            "The run did not record this archive.",
        ));
    }
    if let Some(l) = lines
        .iter()
        .find(|l| l.verdict != "not_kept" && !is_twin(l))
    {
        return Err(refuse(
            "kept_in_run",
            format!(
                "The run kept or did not settle this archive at another location (verdict {}, reason {}).",
                l.verdict, l.reason
            ),
        ));
    }
    let not_kept = || lines.iter().filter(|l| l.verdict == "not_kept");
    let extracted: Vec<_> = not_kept().filter(|l| l.reason == "extracted").collect();
    let Some(first) = extracted.first() else {
        return Err(refuse(
            "not_extracted_in_run",
            "The run did not extract this archive itself.",
        ));
    };
    if not_kept().any(|l| !matches!(l.reason.as_str(), "extracted" | "seen_in_run")) {
        return Err(refuse("not_extracted_in_run", "An unexpected decision."));
    }
    for l in &extracted {
        if let Some(flag) = l.flags.split(',').find(|f| !harmless(f)) {
            return Err(refuse(
                "archive_flagged",
                format!("The archive was flagged `{flag}`."),
            ));
        }
        if (l.members, l.member_bytes) != (first.members, first.member_bytes) {
            return Err(refuse(
                "conflicting_decisions",
                "The run recorded different extractions.",
            ));
        }
    }
    let (Some(members), Some(member_bytes)) = (first.members, first.member_bytes) else {
        return Err(refuse(
            "no_extraction_marker",
            "The run's line has no `extracted` marker (members and member_bytes).",
        ));
    };
    if members == 0 {
        return Err(refuse(
            "extraction_incomplete",
            "The archive has no members.",
        ));
    }
    let reopened = extracted.iter().any(|l| l.reopened);
    let m = &a.members;
    if m.total != members {
        return Err(refuse(
            "members_missing",
            format!("{} of {members} member lines are projected.", m.total),
        ));
    }
    if m.bytes != member_bytes {
        return Err(refuse(
            "members_missing",
            "The projected members' sizes do not add up to the marker's member_bytes.",
        ));
    }
    if m.bad > 0 {
        return Err(refuse(
            "member_not_held",
            format!(
                "{} members failed, were skipped, encrypted or otherwise not held.",
                m.bad
            ),
        ));
    }
    if m.unstored > 0 {
        return Err(refuse(
            "member_blob_missing",
            format!("{} held members' blobs are no longer indexed.", m.unstored),
        ));
    }
    if m.held + m.nested != m.total || (m.nested > 0) != !a.nested.is_empty() {
        return Err(refuse("members_missing", "The member counts disagree."));
    }
    if !a.nested.is_empty() && depth >= MAX_DEPTH {
        return Err(refuse("too_deep", "Archives nest too deeply to prove."));
    }
    let mut nested = Vec::new();
    for n in &a.nested {
        if n == sha {
            return Err(refuse("nested_unproven", "An archive contains itself."));
        }
        let (_, _, _, deeper) = judge_archive(facts, n, depth + 1).map_err(|r| Refusal {
            reason: "nested_unproven",
            detail: format!("A nested archive: {} ({})", r.detail, r.reason),
        })?;
        nested.push(n.clone());
        nested.extend(deeper);
    }
    nested.sort();
    nested.dedup();
    Ok((members, member_bytes, reopened, nested))
}

/// The blob rule: the index holds it as a zip archive at its blob key, no deletion of it is
/// under way, the archive rule holds for it, the run's `not_kept` or twin lines account for every
/// sighting of it, and no record or transform link names it.
pub fn judge(run: &RunEvidence, f: &BlobFacts) -> Result<Evidence, Refusal> {
    let Some(blob) = &f.blob else {
        return Err(match f.deletions.iter().find(|d| d.1 == "deleting") {
            Some(_) => refuse(
                "deletion_in_progress",
                "A deletion of it has started; apply that plan again to finish it.",
            ),
            None if f.deletions.iter().any(|d| d.1 == "deleted") => {
                refuse("already_deleted", "It was deleted.")
            }
            None => refuse("not_stored", "The index holds no stored blob with it."),
        });
    };
    if f.deletions.iter().any(|d| d.1 == "deleting") {
        return Err(refuse(
            "deletion_in_progress",
            "A deletion of it has started; apply that plan again to finish it.",
        ));
    }
    if blob.kind != "archive" || blob.mime != ZIP {
        return Err(refuse("not_archive", "It is not a zip archive."));
    }
    if blob.r2_key != crate::blob_key(&f.sha256) {
        return Err(refuse(
            "not_archive",
            "It is not at its content-addressed key.",
        ));
    }
    if f.nested_unread {
        return Err(refuse(
            "too_many_nested",
            "Too many nested archives to read.",
        ));
    }
    let (members, member_bytes, reopened, nested) = judge_archive(f, &f.sha256, 0)?;
    let mut sightings: Vec<String> = f.archives[&f.sha256]
        .lines
        .iter()
        .map(|l| l.sighting.clone())
        .collect();
    sightings.sort();
    sightings.dedup();
    if sightings.len() > MAX_SIGHTINGS || f.sightings as usize > MAX_SIGHTINGS {
        return Err(refuse("too_many_sightings", "It has too many sightings."));
    }
    if f.covered < f.sightings {
        return Err(refuse(
            "referenced_elsewhere",
            format!(
                "{} other sightings (another source location, or a member of another archive) \
                 keep it.",
                f.sightings - f.covered
            ),
        ));
    }
    if f.records > 0 {
        return Err(refuse(
            "referenced_by_record",
            "A record of the data store names it.",
        ));
    }
    if f.transforms > 0 {
        return Err(refuse(
            "transform_linked",
            "It is the original of a transform output.",
        ));
    }
    Ok(Evidence {
        run: run.run.clone(),
        sha256: f.sha256.clone(),
        size: blob.size,
        r2_key: blob.r2_key.clone(),
        mime: blob.mime.clone(),
        blake3: blob.blake3.clone(),
        parts: run.parts,
        sightings,
        members,
        member_bytes,
        reopened,
        nested,
    })
}

// ---- reading the facts ----

/// What the Data Worker answers from D1 and R2; the smoke suite answers from SQLite and a map.
#[allow(async_fn_in_trait)]
pub trait Store {
    /// The rows of one query, as JSON objects.
    async fn rows(&self, s: &Statement) -> Result<Vec<Value>, String>;
    /// The rows of one query in the rebuildable catalog.
    async fn catalog_rows(&self, s: &Statement) -> Result<Vec<Value>, String>;
    /// Runs statements as one transaction in the main database.
    async fn batch(&self, s: Vec<Statement>) -> Result<(), String>;
    /// The size and `sha256` metadata of the object at `key`, if any.
    async fn head(&self, key: &str) -> Result<Option<(u64, Option<String>)>, String>;
    /// Deletes the object at `key`; deleting nothing succeeds.
    async fn delete(&self, key: &str) -> Result<(), String>;
}

/// Checks held hashes against the main D1. Pages keep the catalog response and the JSON
/// parameter to the index count well below D1's 2 MiB limit.
async fn missing_members<S: Store>(s: &S, run: &str, sha: &str) -> Result<u64, String> {
    const PAGE: usize = 2048;
    let mut after = String::new();
    loop {
        let rows = s
            .catalog_rows(&statement(
                "SELECT DISTINCT sha256 FROM archive_delete_members \
WHERE run = ? AND parent_sha256 = ? AND class = 2 AND sha256 > ? \
ORDER BY sha256 LIMIT ?",
                vec![json!(run), json!(sha), json!(after), json!(PAGE)],
            ))
            .await?;
        let hashes: Vec<String> = rows.iter().map(|r| text(r, "sha256")).collect();
        if hashes.is_empty() {
            return Ok(0);
        }
        let missing = s
            .rows(&statement(
                "SELECT COUNT(*) AS missing FROM json_each(?) WHERE NOT EXISTS \
(SELECT 1 FROM index_blobs WHERE sha256 = value)",
                vec![json!(
                    serde_json::to_string(&hashes).map_err(|e| e.to_string())?
                )],
            ))
            .await?;
        let missing = missing
            .first()
            .map_or(hashes.len() as u64, |r| int(r, "missing"));
        if missing > 0 || hashes.len() < PAGE {
            return Ok(missing);
        }
        after = hashes.last().cloned().unwrap_or_default();
    }
}

async fn archive_facts<S: Store>(s: &S, run: &str, sha: &str) -> Result<ArchiveFacts, String> {
    let lines = s
        .catalog_rows(&statement(
            "SELECT sighting, verdict, reason, flags, members, member_bytes, reopened \
FROM archive_delete_archives \
WHERE run = ? AND sha256 = ? ORDER BY sighting LIMIT ?",
            vec![json!(run), json!(sha), json!(MAX_SIGHTINGS + 1)],
        ))
        .await?
        .iter()
        .map(|r| ArchiveLine {
            sighting: text(r, "sighting"),
            verdict: text(r, "verdict"),
            reason: text(r, "reason"),
            flags: text(r, "flags"),
            members: opt_int(r, "members"),
            member_bytes: opt_int(r, "member_bytes"),
            reopened: int(r, "reopened") == 1,
        })
        .collect();
    let tally = s
        .catalog_rows(&statement(
            "SELECT COUNT(*) AS total, COALESCE(SUM(m.size), 0) AS bytes, \
COALESCE(SUM(m.class = 2), 0) AS held, \
COALESCE(SUM(m.class = 1), 0) AS nested, COALESCE(SUM(m.class = 0), 0) AS bad \
FROM archive_delete_members m WHERE m.run = ? AND m.parent_sha256 = ?",
            vec![json!(run), json!(sha)],
        ))
        .await?;
    let row = tally.first().cloned().unwrap_or(Value::Null);
    let nested = s
        .catalog_rows(&statement(
            "SELECT DISTINCT sha256 FROM archive_delete_members \
WHERE run = ? AND parent_sha256 = ? AND class = 1 ORDER BY sha256 LIMIT ?",
            vec![json!(run), json!(sha), json!(MAX_NESTED + 1)],
        ))
        .await?
        .iter()
        .map(|r| text(r, "sha256"))
        .collect();
    Ok(ArchiveFacts {
        lines,
        members: Members {
            total: int(&row, "total"),
            bytes: int(&row, "bytes"),
            held: int(&row, "held"),
            nested: int(&row, "nested"),
            bad: int(&row, "bad"),
            unstored: if int(&row, "held") == 0 {
                0
            } else {
                missing_members(s, run, sha).await?
            },
        },
        nested,
    })
}

/// Reads what [`judge`] decides on for blob `sha` in `run`: a bounded number of queries.
pub async fn blob_facts<S: Store>(s: &S, run: &str, sha: &str) -> Result<BlobFacts, String> {
    let blob = s
        .rows(&statement(
            "SELECT size, mime, kind, r2_key, blake3 FROM index_blobs WHERE sha256 = ?",
            vec![json!(sha)],
        ))
        .await?
        .first()
        .map(|r| IndexedBlob {
            size: int(r, "size"),
            mime: text(r, "mime"),
            kind: text(r, "kind"),
            r2_key: text(r, "r2_key"),
            blake3: text(r, "blake3"),
        });
    let deletions = s
        .rows(&statement(
            "SELECT approval, state FROM archive_deletions WHERE sha256 = ? ORDER BY approval LIMIT 16",
            vec![json!(sha)],
        ))
        .await?
        .iter()
        .map(|r| (text(r, "approval"), text(r, "state")))
        .collect();
    let mut archives = BTreeMap::new();
    let mut queue = vec![sha.to_string()];
    let mut nested_unread = false;
    while let Some(next) = queue.pop() {
        if archives.contains_key(&next) {
            continue;
        }
        if archives.len() > MAX_NESTED {
            nested_unread = true;
            break;
        }
        let facts = archive_facts(s, run, &next).await?;
        if facts.nested.len() > MAX_NESTED {
            nested_unread = true;
        }
        queue.extend(facts.nested.iter().cloned());
        archives.insert(next, facts);
    }
    let mut approved_sightings: Vec<&str> = archives
        .get(sha)
        .into_iter()
        .flat_map(|a| &a.lines)
        .filter(|l| l.verdict == "not_kept" || is_twin(l))
        .map(|l| l.sighting.as_str())
        .collect();
    approved_sightings.sort_unstable();
    let counts = s
        .rows(&statement(
            "SELECT COUNT(*) AS sightings, COALESCE(SUM(s.id IN (SELECT value FROM json_each(?))), 0) \
AS covered FROM index_sightings s WHERE s.sha256 = ?",
            vec![json!(serde_json::to_string(&approved_sightings).map_err(|e| e.to_string())?), json!(sha)],
        ))
        .await?;
    let records = s
        .rows(&statement(
            "SELECT COUNT(*) AS n FROM items WHERE sha256 = ?",
            vec![json!(sha)],
        ))
        .await?;
    let transforms = s
        .rows(&statement(
            "SELECT COUNT(*) AS n FROM index_hints WHERE a = ? \
AND kind IN ('transform_exact', 'transform_ambiguous')",
            vec![json!(sha)],
        ))
        .await?;
    let first = |rows: &[Value], key: &str| rows.first().map_or(0, |r| int(r, key));
    Ok(BlobFacts {
        sha256: sha.to_string(),
        blob,
        deletions,
        archives,
        nested_unread,
        sightings: first(&counts, "sightings"),
        covered: first(&counts, "covered"),
        records: first(&records, "n"),
        transforms: first(&transforms, "n"),
    })
}

/// The run's extracted archives after `after`, to be checked against the main index.
pub fn candidates(run: &str, after: &str, limit: usize) -> Statement {
    statement(
        "SELECT DISTINCT a.sha256 FROM archive_delete_archives a \
WHERE a.run = ? AND a.verdict = 'not_kept' AND a.reason = 'extracted' AND a.sha256 > ? \
ORDER BY a.sha256 LIMIT ?",
        vec![json!(run), json!(after), json!(limit)],
    )
}

/// One eligible blob as a review answers it.
fn eligible_view(e: &Evidence) -> Value {
    json!({
        "sha256": e.sha256, "size": e.size, "evidence_digest": evidence_digest(e),
        "evidence": e,
    })
}

/// `review`: the eligible blobs among `args`' (or the run's next candidates), each with its
/// evidence and digest, and the refused ones with a reason each. Reads only.
pub async fn review<S: Store>(s: &S, run: &RunFacts, args: &Review) -> Result<Value, String> {
    let run_evidence = match judge_run(run) {
        Ok(e) => e,
        Err(r) => {
            return Ok(json!({
                "run": run.run, "run_refused": r, "eligible": [], "refused": [],
                "next_cursor": null,
            }));
        }
    };
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_ITEMS);
    let (list, next) = match &args.sha256s {
        Some(list) => {
            let mut list = list.clone();
            list.sort();
            list.dedup();
            (list, None)
        }
        None => {
            let rows = s
                .catalog_rows(&candidates(
                    &run.run,
                    args.cursor.as_deref().unwrap_or(""),
                    limit + 1,
                ))
                .await?;
            let mut list: Vec<String> = rows.iter().map(|r| text(r, "sha256")).collect();
            let next = if list.len() > limit {
                list.truncate(limit);
                list.last().cloned()
            } else {
                None
            };
            let indexed = s.rows(&statement(
                "SELECT sha256 FROM index_blobs WHERE sha256 IN (SELECT value FROM json_each(?)) \
ORDER BY sha256",
                vec![json!(serde_json::to_string(&list).map_err(|e| e.to_string())?)],
            )).await?;
            (
                indexed.iter().map(|row| text(row, "sha256")).collect(),
                next,
            )
        }
    };
    let mut eligible = Vec::new();
    let mut refused = Vec::new();
    let mut bytes = 0u64;
    for sha in &list {
        let facts = blob_facts(s, &run.run, sha).await?;
        match judge(&run_evidence, &facts) {
            Ok(e) => {
                bytes += e.size;
                eligible.push(eligible_view(&e));
            }
            Err(r) => {
                refused.push(json!({ "sha256": sha, "reason": r.reason, "detail": r.detail }))
            }
        }
    }
    Ok(json!({
        "run": run.run, "parts": run_evidence.parts, "eligible": eligible, "refused": refused,
        "eligible_bytes": bytes, "next_cursor": next,
    }))
}

// ---- the deletion ----

fn audit(approval: &str, sha: &str, step: &str, now_ms: i64, detail: &str) -> Statement {
    statement(
        "INSERT OR IGNORE INTO archive_delete_audit (approval, sha256, step, at_ms, detail) \
VALUES (?, ?, ?, ?, ?)",
        vec![
            json!(approval),
            json!(sha),
            json!(step),
            json!(now_ms),
            json!(detail),
        ],
    )
}

/// The first step of one blob's deletion, one transaction: the tombstone, only if the index
/// still holds the blob as approved, no sighting outside the evidence names it, and no record
/// or transform link names it; then the index row, only under that tombstone; and the audit line.
pub fn begin(approval: &str, run: &str, e: &Evidence, digest: &str, now_ms: i64) -> Vec<Statement> {
    vec![
        statement(
            "INSERT INTO archive_deletions \
(sha256, approval, run, r2_key, size, evidence, state, started_ms) \
SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'deleting', ?7 \
WHERE EXISTS (SELECT 1 FROM index_blobs WHERE sha256 = ?1 AND size = ?5 AND r2_key = ?4 \
AND mime = ?9 AND kind = 'archive' AND blake3 = ?10) \
AND NOT EXISTS (SELECT 1 FROM archive_deletions WHERE sha256 = ?1 AND state = 'deleting') \
AND NOT EXISTS (SELECT 1 FROM index_sightings s WHERE s.sha256 = ?1 AND s.id NOT IN \
(SELECT value FROM json_each(?8))) \
AND NOT EXISTS (SELECT 1 FROM items WHERE sha256 = ?1) \
AND NOT EXISTS (SELECT 1 FROM index_hints WHERE a = ?1 \
AND kind IN ('transform_exact', 'transform_ambiguous')) \
ON CONFLICT DO NOTHING",
            vec![
                json!(e.sha256),
                json!(approval),
                json!(run),
                json!(e.r2_key),
                json!(e.size),
                json!(digest),
                json!(now_ms),
                json!(json!(e.sightings).to_string()),
                json!(e.mime),
                json!(e.blake3),
            ],
        ),
        statement(
            "DELETE FROM index_blobs WHERE sha256 = ?1 AND EXISTS (SELECT 1 FROM archive_deletions d \
WHERE d.sha256 = ?1 AND d.approval = ?2 AND d.state = 'deleting')",
            vec![json!(e.sha256), json!(approval)],
        ),
        statement(
            "INSERT OR IGNORE INTO archive_delete_audit (approval, sha256, step, at_ms, detail) \
SELECT ?1, ?2, 'index_removed', ?3, ?4 FROM archive_deletions \
WHERE approval = ?1 AND sha256 = ?2 AND state = 'deleting'",
            vec![
                json!(approval),
                json!(e.sha256),
                json!(now_ms),
                json!(digest),
            ],
        ),
    ]
}

/// The last step: the tombstone closed, and its audit line.
pub fn finish(approval: &str, sha: &str, now_ms: i64, detail: &str) -> Vec<Statement> {
    vec![
        statement(
            "UPDATE archive_deletions SET state = 'deleted', finished_ms = ? \
WHERE sha256 = ? AND approval = ? AND state = 'deleting'",
            vec![json!(now_ms), json!(sha), json!(approval)],
        ),
        audit(approval, sha, "object_deleted", now_ms, detail),
    ]
}

fn outcome(sha: &str, state: &str, reason: Option<&Refusal>) -> Value {
    json!({
        "sha256": sha, "outcome": state,
        "reason": reason.map(|r| r.reason), "detail": reason.map(|r| r.detail.clone()),
    })
}

/// `apply`: deletes the approved blobs of `args`, each re-judged now with the same evidence
/// digest. Resumes a deletion this approval started; one already finished answers
/// `already_deleted`; one whose evidence changed is left as it is (`refused`). Every step is
/// idempotent, and no step leaves an index row for an object it deleted.
pub async fn apply<S: Store>(
    s: &S,
    run: &RunFacts,
    args: &Apply,
    now_ms: i64,
) -> Result<Value, Refusal> {
    if args.run != run.run {
        return Err(refuse("invalid", "Not an approved plan's list."));
    }
    apply_bound(s, &run.instance, judge_run(run), args, now_ms).await
}

/// Resumes fenced items from their durable state when the catalog cannot be read. Unstarted
/// items are refused until the same approved plan can be re-judged.
pub async fn resume<S: Store>(
    s: &S,
    instance: &str,
    problem: String,
    args: &Apply,
    now_ms: i64,
) -> Result<Value, Refusal> {
    apply_bound(
        s,
        instance,
        Err(refuse("evidence_unavailable", problem)),
        args,
        now_ms,
    )
    .await
}

async fn apply_bound<S: Store>(
    s: &S,
    instance: &str,
    run_evidence: Result<RunEvidence, Refusal>,
    args: &Apply,
    now_ms: i64,
) -> Result<Value, Refusal> {
    let fail = |e: String| refuse("unavailable", e);
    if !args.valid() {
        return Err(refuse("invalid", "Not an approved plan's list."));
    }
    let items = serde_json::to_string(&args.items).unwrap_or_default();
    s.batch(vec![statement(
        "INSERT INTO archive_delete_jobs (approval, instance, run, items, created_ms) \
VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        vec![
            json!(args.approval),
            json!(instance),
            json!(args.run),
            json!(items),
            json!(now_ms),
        ],
    )])
    .await
    .map_err(fail)?;
    let job = s
        .rows(&statement(
            "SELECT instance, run, items FROM archive_delete_jobs WHERE approval = ?",
            vec![json!(args.approval)],
        ))
        .await
        .map_err(fail)?;
    if !job.first().is_some_and(|j| {
        text(j, "instance") == instance && text(j, "run") == args.run && text(j, "items") == items
    }) {
        return Err(refuse(
            "changed",
            "This approval was used for another list of blobs.",
        ));
    }
    let mut outcomes = Vec::new();
    let mut deleted_bytes = 0u64;
    for item in &args.items {
        let sha = item.sha256.as_str();
        let mine = s
            .rows(&statement(
                "SELECT state, r2_key, size FROM archive_deletions WHERE sha256 = ? AND approval = ?",
                vec![json!(sha), json!(args.approval)],
            ))
            .await
            .map_err(fail)?;
        let key = match mine.first() {
            Some(row) if text(row, "state") == "deleted" => {
                outcomes.push(outcome(sha, "already_deleted", None));
                continue;
            }
            // Started by this approval: finish it, whatever the evidence says now.
            Some(row) => text(row, "r2_key"),
            None => {
                let r = match &run_evidence {
                    Ok(r) => r,
                    Err(why) => {
                        outcomes.push(outcome(sha, "refused", Some(why)));
                        continue;
                    }
                };
                let facts = blob_facts(s, &args.run, sha).await.map_err(fail)?;
                let e = match judge(r, &facts) {
                    Ok(e) => e,
                    Err(why) => {
                        let _ = s
                            .batch(vec![audit(
                                &args.approval,
                                sha,
                                "refused",
                                now_ms,
                                why.reason,
                            )])
                            .await;
                        outcomes.push(outcome(sha, "refused", Some(&why)));
                        continue;
                    }
                };
                let digest = evidence_digest(&e);
                if digest != item.evidence_digest || e.size != item.size {
                    let why = refuse(
                        "evidence_changed",
                        "The evidence differs from what was approved; plan again.",
                    );
                    let _ = s
                        .batch(vec![audit(
                            &args.approval,
                            sha,
                            "refused",
                            now_ms,
                            why.reason,
                        )])
                        .await;
                    outcomes.push(outcome(sha, "refused", Some(&why)));
                    continue;
                }
                // The object must be the blob approved: its size, and its hash when recorded.
                match s.head(&e.r2_key).await.map_err(fail)? {
                    Some((size, meta))
                        if size != e.size || meta.as_deref().is_some_and(|m| m != e.sha256) =>
                    {
                        let why = refuse(
                            "object_mismatch",
                            "The stored object is not the indexed blob; nothing was changed.",
                        );
                        outcomes.push(outcome(sha, "refused", Some(&why)));
                        continue;
                    }
                    _ => {}
                }
                s.batch(begin(&args.approval, &args.run, &e, &digest, now_ms))
                    .await
                    .map_err(fail)?;
                let started = s
                    .rows(&statement(
                        "SELECT r2_key FROM archive_deletions WHERE sha256 = ? AND approval = ? \
AND state = 'deleting'",
                        vec![json!(sha), json!(args.approval)],
                    ))
                    .await
                    .map_err(fail)?;
                if started.is_empty() {
                    let why = refuse(
                        "changed",
                        "The index, references, or deletion state changed; nothing was deleted.",
                    );
                    outcomes.push(outcome(sha, "refused", Some(&why)));
                    continue;
                }
                e.r2_key
            }
        };
        if key != crate::blob_key(sha) {
            return Err(refuse("invalid", "A deletion record names another key."));
        }
        s.delete(&key).await.map_err(fail)?;
        s.batch(finish(&args.approval, sha, now_ms, "deleted"))
            .await
            .map_err(fail)?;
        deleted_bytes += item.size;
        outcomes.push(outcome(sha, "deleted", None));
    }
    Ok(json!({
        "approval": args.approval, "run": args.run, "outcomes": outcomes,
        "deleted_bytes": deleted_bytes,
    }))
}
