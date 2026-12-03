//! Per-run manifest history. This projection never attests that payload bytes are stored.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    archive::Flag, decide::Verdict, index::Statement, manifest::ManifestLine, metrics::Kind,
};

/// The original history projection migration, retained for existing databases.
pub const LEGACY_MIGRATION: &str = "0009_data_browse_history";
/// Rebuilds history from immutable manifest parts.
pub const MIGRATION: &str = "0013_compact_browse_history";
/// Replaces the drained legacy tables and their indexes with empty compact tables.
pub const SCHEMA: &str = include_str!("browse_run.sql");
pub const BACKFILL_PATH: &str = "/ingest/browse-backfill";
pub const REPLAY_LINES: usize = 256;
/// Original schema for databases created before the compact projection.
pub const LEGACY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS browse_run_parts (\
    run TEXT NOT NULL, part INTEGER NOT NULL, lines INTEGER NOT NULL, invalid INTEGER NOT NULL, \
    PRIMARY KEY (run, part));\
    CREATE TABLE IF NOT EXISTS browse_run_entries (\
    run TEXT NOT NULL, part INTEGER NOT NULL, line INTEGER NOT NULL, verdict TEXT NOT NULL, \
    reason TEXT NOT NULL, entry TEXT NOT NULL, PRIMARY KEY (run, part, line));\
    CREATE INDEX IF NOT EXISTS browse_file_run_hash \
    ON browse_run_entries(json_extract(entry, '$.sha256'),run) WHERE json_extract(entry, '$.dry_run')=0;\
    CREATE INDEX IF NOT EXISTS browse_file_run_sighting \
    ON browse_run_entries(json_extract(entry, '$.sighting'),run) WHERE json_extract(entry, '$.dry_run')=0;";

/// Bound both per-response work and at-most-once writes to the live projection.
pub const MAX_PAGE: usize = 50;
pub const SCAN_LINES: usize = 256;
pub const LIVE_LINES: usize = crate::manifest::PART_LINES;
pub const MAX_PART: u32 = 99_999_999;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Cursor {
    pub part: u32,
    pub line: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub run: String,
    #[serde(default)]
    pub cursor: Cursor,
    pub verdict: Option<String>,
    pub reason: Option<String>,
    pub limit: Option<usize>,
    pub replay: Option<bool>,
}

pub fn part_of(key: &str) -> Option<(&str, u32)> {
    if !crate::protocol::is_manifest_part(key) {
        return None;
    }
    let tail = key.strip_prefix("ingest/runs/")?;
    let (run, part) = tail.split_once("/manifest/")?;
    crate::container_job::valid_run(run)
        .then_some((run, part.strip_suffix(".jsonl")?.parse().ok()?))
}

fn atom(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

impl Query {
    pub fn valid(&self) -> bool {
        crate::container_job::valid_run(&self.run)
            && self.cursor.part <= MAX_PART
            && self.cursor.line <= crate::managed_destination::MAX_CONTROL as usize
            && self.limit.is_none_or(|n| (1..=MAX_PAGE).contains(&n))
            && self.verdict.as_deref().is_none_or(|s| {
                matches!(
                    s,
                    "stored"
                        | "duplicate"
                        | "unchanged"
                        | "failed"
                        | "skipped"
                        | "conflict"
                        | "would_upload"
                        | "not_kept"
                )
            })
            && self.reason.as_deref().is_none_or(atom)
    }

    pub fn matches(&self, entry: &Value) -> bool {
        self.verdict
            .as_deref()
            .is_none_or(|wanted| entry["verdict"] == wanted)
            && self.reason.as_deref().is_none_or(|wanted| {
                entry["reason"] == wanted
                    || entry["not_opened"]["reason"] == wanted
                    || entry["flags"]
                        .as_array()
                        .is_some_and(|flags| flags.iter().any(|flag| flag == wanted))
            })
    }
}

fn path(s: &str) -> &str {
    if s.len() <= 2048 {
        return s;
    }
    // Preserve a visible prefix on unusually large legacy archive paths.
    let mut boundary = 2048;
    while !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &s[..boundary]
}

pub fn entry(cursor: Cursor, line: &ManifestLine, dry_run: bool) -> Value {
    let verdict = match line.verdict {
        Verdict::Upload if dry_run => "would_upload",
        Verdict::Upload => "stored",
        Verdict::WouldUpload => "would_upload",
        Verdict::Duplicate => "duplicate",
        Verdict::Conflict => "conflict",
        Verdict::Failed => "failed",
        Verdict::Skipped => "skipped",
        Verdict::Unchanged => "unchanged",
        Verdict::NotKept => "not_kept",
    };
    let archive_disposition = if line.verdict == Verdict::NotKept {
        Some("extracted_not_kept")
    } else if line.not_opened.is_some() || line.flags.contains(&Flag::NotOpened) {
        Some("not_opened")
    } else if line.kind == Kind::Archive && !line.flags.is_empty() {
        Some("flagged")
    } else {
        None
    };
    let mut origin = json!({
        "account": path(&line.origin.account),
        "bucket": path(&line.origin.bucket),
        "key": path(&line.origin.key),
    });
    if let Some(mail) = &line.origin.mail {
        origin["mail"] = json!(mail);
    }
    json!({
        "cursor": cursor, "sighting": line.id, "verdict": verdict, "reason": line.reason, "dry_run": dry_run,
        "origin": origin,
        "member": line.member.as_ref().map(|member| json!({"path":path(&member.path),"index":member.index,"depth":member.depth})),
        "path_truncated": line.origin.key.len() > 2048 || line.member.as_ref().is_some_and(|m| m.path.len() > 2048),
        "sha256": (line.sha256.len() == 64).then_some(&line.sha256), "size": line.size, "kind": line.kind, "flags": line.flags,
        "archive_disposition": archive_disposition, "not_opened": line.not_opened, "at_ms": line.at_ms,
    })
}

/// Prepare an entry for insertion, with a byte range excluding the terminating LF (if any).
/// The range may include a trailing CR, which is valid JSON whitespace.
pub fn indexed_entry(
    cursor: Cursor,
    line: &ManifestLine,
    dry_run: bool,
    offset: u64,
    length: usize,
) -> Value {
    let mut row = entry(cursor, line, dry_run);
    let exact = |s: &str| path(s).len() == s.len() && !s.contains('\0');
    row["_index"] = json!({
        "offset": offset,
        "length": length,
        "full_paths": line.origin.mail.is_none() && exact(&line.origin.account) && exact(&line.origin.bucket)
            && exact(&line.origin.key) && line.member.as_ref().is_none_or(|m| exact(&m.path)),
    });
    row
}

/// List runs that mention a hash or sighting in a non-dry-run manifest.
pub fn file_runs(id: &str, by_hash: bool, after: &str, limit: usize) -> Statement {
    let key = if by_hash { "sha256" } else { "sighting" };
    let lookup = if crate::browse_call::sha256(id) {
        "unhex(?1)"
    } else {
        "?1"
    };
    Statement {
        sql: format!(
            "SELECT r.name AS run FROM (SELECT DISTINCT run FROM browse_history_entries
             WHERE {key}={lookup} AND dry_run=0) h JOIN browse_run_names r ON r.id=h.run
             WHERE r.name>?2 ORDER BY r.name LIMIT ?3"
        ),
        params: vec![json!(id), json!(after), json!(limit)],
    }
}

/// Read a page within one part, starting at the cursor (inclusive).
/// Rows with no rendered entry carry the manifest range needed to reconstruct it.
pub fn page(run: &str, cursor: Cursor, limit: usize) -> Statement {
    Statement {
        sql: include_str!("browse_run_page.sql").into(),
        params: vec![
            json!(run),
            json!(cursor.part),
            json!(cursor.line),
            json!(limit),
        ],
    }
}

/// Index a complete live part, including a marker recording total and invalid lines.
pub fn indexed_part(run: &str, part: u32, text: &str, dry_run: bool) -> Vec<Statement> {
    let mut entries = Vec::new();
    let mut invalid = 0;
    let mut lines = 0;
    let mut offset = 0;
    for (line, raw) in text.split_inclusive('\n').enumerate() {
        if line == LIVE_LINES {
            // Larger files are browsed directly from their immutable manifest parts.
            return Vec::new();
        }
        lines += 1;
        let text = raw.strip_suffix('\n').unwrap_or(raw);
        match serde_json::from_str::<ManifestLine>(text) {
            Ok(value) => entries.push(indexed_entry(
                Cursor { part, line },
                &value,
                dry_run,
                offset,
                text.len(),
            )),
            Err(_) => invalid += 1,
        }
        offset += raw.len() as u64;
    }
    let mut statements = indexed_entries(run, part, &entries);
    statements.push(mark_part(run, part, lines, invalid));
    statements
}

/// Insert a slice produced by [`indexed_entry`]. Completed parts and existing rows win on retry.
pub fn indexed_entries(run: &str, part: u32, entries: &[Value]) -> Vec<Statement> {
    let register = Statement {
        sql: "INSERT INTO browse_run_names(name) VALUES (?) ON CONFLICT DO NOTHING".into(),
        params: vec![json!(run)],
    };
    std::iter::once(register)
        .chain(entries.chunks(32).map(|chunk| Statement {
            sql: include_str!("browse_run_insert.sql").into(),
            params: vec![
                json!(run),
                json!(part),
                json!(Value::Array(chunk.to_vec()).to_string()),
            ],
        }))
        .collect()
}

pub fn mark_part(run: &str, part: u32, lines: usize, invalid: usize) -> Statement {
    Statement {
        sql: "INSERT INTO browse_history_parts (run,part,lines,invalid) VALUES (?,?,?,?) ON CONFLICT DO NOTHING".into(),
        params: vec![json!(run), json!(part), json!(lines), json!(invalid)],
    }
}

/// Frame one bounded byte-range read. Preserve the final partial line until a
/// subsequent range can read it whole; the caller checkpoints only consumed bytes.
pub fn replay_frame(bytes: &[u8], eof: bool) -> (Vec<&[u8]>, usize) {
    let mut consumed = 0;
    let mut lines = Vec::new();
    for raw in bytes
        .split_inclusive(|&byte| byte == b'\n')
        .take(REPLAY_LINES)
    {
        if let Some(line) = raw.strip_suffix(b"\n") {
            lines.push(line);
        } else if eof {
            lines.push(raw);
        } else {
            break;
        }
        consumed += raw.len();
    }
    (lines, consumed)
}
