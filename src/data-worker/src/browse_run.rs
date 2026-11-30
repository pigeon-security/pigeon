//! Bounded history pages sourced from the owning instance's private manifest bucket.
use pigeon_ingest::{
    browse_run::{self as history, Cursor, MAX_PART, Query, SCAN_LINES},
    index::Statement,
    managed_destination::MAX_CONTROL,
    manifest::{self, Checkpoint, JobSpec, ManifestLine, RunState, Status},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use worker::{Bucket, Env, Response, Result};

const MAX_PARTS_PER_PAGE: usize = 4;
const MAX_PAGE_BYTES: usize = 512 * 1024;

fn statement(sql: &str, params: Vec<Value>) -> Statement {
    Statement {
        sql: sql.into(),
        params,
    }
}

pub(super) async fn object_json<T: DeserializeOwned>(
    bucket: &Bucket,
    key: String,
) -> Result<Option<T>> {
    let Some(object) = bucket.get(key).execute().await? else {
        return Ok(None);
    };
    if object.size() > 1024 * 1024 {
        return Ok(None);
    }
    let Some(body) = object.body() else {
        return Ok(None);
    };
    Ok(serde_json::from_slice(&body.bytes().await?).ok())
}

pub(super) async fn ready(env: &Env) -> bool {
    super::store::rows(
        env,
        &statement(
            "SELECT 1 FROM migrations WHERE id = ?",
            vec![json!(history::MIGRATION)],
        ),
    )
    .await
    .is_ok_and(|rows| !rows.is_empty())
}

/// A best-effort outcome projection independent of the dedupe index. The original JSONL
/// remains authoritative and is always readable without applying the new migration.
pub(crate) async fn live_part(env: &Env, key: &str, text: &str, dry_run: bool) -> Result<()> {
    let Some((run, part)) = history::part_of(key) else {
        return Ok(());
    };
    if !ready(env).await {
        return Ok(());
    }
    apply_statements(env, history::indexed_part(run, part, text, dry_run)).await
}

pub(super) async fn apply_statements(env: &Env, statements: Vec<Statement>) -> Result<()> {
    let db = env.d1("DB")?;
    for statements in statements.chunks(50) {
        let prepared = statements
            .iter()
            .map(|statement| {
                db.prepare(&statement.sql).bind(
                    &statement
                        .params
                        .iter()
                        .map(super::store::js)
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Result<Vec<_>>>()?;
        for result in db.batch(prepared).await? {
            if result.error().is_some() {
                return Err(super::fail("run history index write failed"));
            }
        }
    }
    Ok(())
}

/// Read a verified run's immutable parts. The caller can resume after a sparse filter page
/// with its cursor. This does not write either the manifest bucket or D1.
pub(crate) async fn entries(env: &Env, body: Value) -> Result<Response> {
    let Ok(query) = serde_json::from_value::<Query>(body) else {
        return super::json_answer(400, json!({"error":"invalid run history query"}));
    };
    if !query.valid() {
        return super::json_answer(400, json!({"error":"invalid run history query"}));
    }
    let bucket = env.bucket("DATA")?;
    let run = &query.run;
    let instance = env.var("INSTANCE")?.to_string();
    let Some(job) = object_json::<JobSpec>(&bucket, manifest::job_key(run))
        .await?
        .filter(|job| job.run == *run && job.instance == instance)
    else {
        return super::json_answer(404, json!({"error":"run history was not found"}));
    };
    let indexed = if ready(env).await {
        super::store::rows(env, &statement(
            "SELECT COUNT(*) AS parts, COALESCE(SUM(lines),0) AS lines, COALESCE(SUM(invalid),0) AS invalid_lines FROM browse_run_parts WHERE run = ?",
            vec![json!(run)],
        )).await?.into_iter().next()
    } else {
        None
    };
    let status = object_json::<Status>(&bucket, manifest::status_key(run))
        .await?
        .filter(|s| s.run == *run && s.dry_run == job.dry_run);
    let terminal = status.as_ref().is_some_and(|status| {
        matches!(
            status.state,
            RunState::Done | RunState::Failed | RunState::Stopped
        )
    });
    let expected = object_json::<Checkpoint>(&bucket, manifest::checkpoint_key(run))
        .await?
        .map(|cp| cp.seq);
    let prefix = format!("{}manifest/", manifest::run_prefix(run));
    let mut cursor = query.cursor;
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut scanned = 0;
    let mut invalid = 0;
    let mut gap_start = None;
    let mut coverage = "page_limit";
    let mut resume = true;
    let limit = query.limit.unwrap_or(25);
    'parts: for _ in 0..MAX_PARTS_PER_PAGE {
        let part_key = manifest::part_key(run, u64::from(cursor.part));
        let Some(object) = bucket.get(&part_key).execute().await? else {
            let more = bucket
                .list()
                .prefix(&prefix)
                .start_after(&part_key)
                .limit(1)
                .execute()
                .await?;
            let later = more.objects().first().and_then(|item| {
                history::part_of(&item.key())
                    .filter(|(owner, part)| owner == run && *part > cursor.part)
                    .map(|(_, part)| part)
            });
            if later.is_some()
                || more.truncated()
                || expected.is_some_and(|n| u64::from(cursor.part) < n)
            {
                coverage = "missing_manifest_part";
                gap_start = Some(cursor.part);
                resume = later.is_some() || !terminal;
                if let Some(part) = later {
                    cursor = Cursor { part, line: 0 };
                }
            } else {
                coverage = match (terminal, expected) {
                    (true, Some(_)) => "end_of_terminal_manifest",
                    (true, None) => "terminal_without_checkpoint",
                    (false, _) => "waiting_for_manifest",
                };
                resume = !terminal;
            }
            break;
        };
        let mut projected = None;
        if query.replay == Some(false) && indexed.is_some() {
            projected = super::store::rows(
                env,
                &statement(
                    "SELECT lines,invalid FROM browse_run_parts WHERE run=? AND part=?",
                    vec![json!(run), json!(cursor.part)],
                ),
            )
            .await?
            .into_iter()
            .next();
        }
        if query.replay == Some(false) {
            let Some(part) = projected else {
                coverage = "not_indexed";
                resume = false;
                break;
            };
            let candidates = super::store::rows(env, &statement(
                "SELECT line, entry FROM browse_run_entries WHERE run=? AND part=? AND line>=? ORDER BY line LIMIT ?",
                vec![json!(run),json!(cursor.part),json!(cursor.line),json!(SCAN_LINES + 1)],
            )).await?;
            for candidate in candidates {
                let Some(line) = candidate["line"].as_u64() else {
                    continue;
                };
                let Some(entry) = candidate["entry"]
                    .as_str()
                    .and_then(|v| serde_json::from_str::<Value>(v).ok())
                else {
                    continue;
                };
                cursor.line = line as usize;
                if scanned >= SCAN_LINES || rows.len() >= limit {
                    break 'parts;
                }
                scanned += 1;
                if query.matches(&entry) {
                    bytes += entry.to_string().len();
                    if bytes > MAX_PAGE_BYTES {
                        break 'parts;
                    }
                    rows.push(entry);
                }
                cursor.line += 1;
            }
            invalid += part["invalid"].as_u64().unwrap_or(0) as usize;
        } else {
            if object.size() > MAX_CONTROL {
                coverage = "manifest_part_exceeds_replay_limit";
                resume = false;
                break;
            }
            let Some(body) = object.body() else {
                coverage = "manifest_part_unreadable";
                resume = false;
                break;
            };
            let body = body.bytes().await?;
            let body = body.strip_suffix(b"\n").unwrap_or(&body);
            for (line, raw) in body.split(|&b| b == b'\n').enumerate().skip(cursor.line) {
                if body.is_empty() {
                    break;
                }
                cursor.line = line;
                if scanned >= SCAN_LINES || rows.len() >= limit {
                    break 'parts;
                }
                scanned += 1;
                if let Ok(line) = serde_json::from_slice::<ManifestLine>(raw) {
                    let entry = history::entry(cursor, &line, job.dry_run);
                    if query.matches(&entry) {
                        bytes += entry.to_string().len();
                        if bytes > MAX_PAGE_BYTES {
                            break 'parts;
                        }
                        rows.push(entry);
                    }
                } else {
                    invalid += 1;
                }
                cursor.line += 1;
            }
        }
        if cursor.part == MAX_PART {
            coverage = "manifest_part_limit";
            resume = false;
            break;
        }
        cursor = Cursor {
            part: cursor.part + 1,
            line: 0,
        };
    }
    super::json_answer(
        200,
        json!({
            "run": run, "dry_run": job.dry_run, "entries": rows,
            "next_cursor": resume.then_some(cursor), "coverage": {
                "state": coverage, "terminal": terminal, "checkpoint_parts": expected,
                "indexed": indexed, "scanned_lines": scanned, "invalid_lines": invalid,
                "from": query.cursor, "gap_start": gap_start,
                "source": if query.replay == Some(false) { "live_index" } else { "manifest" },
            },
        }),
    )
}
