//! Owner-activated, checkpointed replay of historical manifest parts into Data's projections.
use pigeon_ingest::{
    browse,
    browse_run::{self as history, Cursor},
    managed_destination::MAX_CONTROL,
    manifest::{self, JobIdentity, ManifestLine},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Bucket, Conditional, Env, Range, Request, Response, Result, Storage};

use crate::{browse_run, fail, json_answer, store};

/// Reserved DO identity outside the valid ingest run ID alphabet.
pub(crate) const JOB: &str = "_browse-history-v1";
pub(crate) const INTERNAL_PATH: &str = "/browse-backfill";
// A compact projection starts at the first part, not at the checkpoint of the dropped table.
const STORAGE_KEY: &str = "browse-history-v2";
const CATALOG_STORAGE_KEY: &str = "browse-catalog-history-v2";
const PREFIX: &str = "ingest/runs/";
const RANGE_BYTES: u64 = 2 * 1024 * 1024;
const TICK_MS: i64 = 2_000;
const MAX_TICKS: u32 = 12_000;
const MAX_RETRIES: u32 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    action: String,
    instance: String,
}

#[derive(Default, Deserialize, Serialize)]
struct Replay {
    after: Option<String>,
    active: Option<Part>,
    parts: u64,
    lines: u64,
    invalid: u64,
    omitted: u64,
    skipped_parts: u64,
    ticks: u32,
    failures: u32,
    complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Part {
    key: String,
    etag: String,
    size: u64,
    offset: u64,
    line: usize,
    invalid: usize,
    omitted: usize,
    dry_run: bool,
}

fn progress(replay: &Replay) -> Value {
    let state = if replay.complete {
        if replay.invalid > 0 || replay.omitted > 0 || replay.skipped_parts > 0 {
            "complete_with_omissions"
        } else {
            "complete"
        }
    } else if replay.ticks >= MAX_TICKS {
        "budget_exhausted"
    } else if replay.failures >= MAX_RETRIES {
        "paused"
    } else if replay.failures > 0 {
        "retrying"
    } else {
        "running"
    };
    json!({"state":state,"parts":replay.parts,"lines":replay.lines,"invalid_lines":replay.invalid,
           "projection_omissions":replay.omitted,"skipped_parts":replay.skipped_parts,
           "error":replay.error})
}

fn storage_key(env: &Env) -> &'static str {
    // A checkpoint against the old main DB must never skip parts in a fresh catalog.
    if store::has_catalog(env) {
        CATALOG_STORAGE_KEY
    } else {
        STORAGE_KEY
    }
}

pub(crate) async fn status(env: &Env) -> Result<Value> {
    let instance = env.var("INSTANCE")?.to_string();
    let body = serde_json::to_vec(&json!({"instance":instance,"action":"status"}))?;
    let mut response = super::to_job(env, JOB, INTERNAL_PATH, body).await?;
    response.json().await
}

pub(crate) async fn command(env: &Env, storage: Storage, req: &mut Request) -> Result<Response> {
    let storage_key = storage_key(env);
    let Ok(command) = req.json::<Command>().await else {
        return json_answer(400, json!({"error":"invalid backfill command"}));
    };
    if command.instance != env.var("INSTANCE")?.to_string() {
        return json_answer(403, json!({"error":"backfill instance mismatch"}));
    }
    if command.action == "status" {
        let replay: Option<Replay> = storage.get(storage_key).await?;
        return json_answer(
            200,
            replay
                .as_ref()
                .map_or_else(|| json!({"state":"not_started"}), progress),
        );
    }
    if command.action != "start" {
        return json_answer(400, json!({"error":"invalid backfill action"}));
    }
    let ready: Result<bool> = async {
        Ok(!store::catalog_rows(env, &browse::ready_query())
            .await?
            .is_empty()
            && browse_run::ready(env).await?)
    }
    .await;
    match ready {
        Ok(true) => (),
        Ok(false) => {
            return json_answer(409, json!({"error":"Data browse migrations are not ready"}));
        }
        Err(error) => return json_answer(502, json!({"error":error.to_string()})),
    }
    env.bucket("DATA")?;
    let existing: Option<Replay> = storage.get(storage_key).await?;
    let new = existing.is_none();
    let mut replay = existing.unwrap_or_default();
    if !replay.complete && replay.ticks < MAX_TICKS {
        // An already-running alarm owns its cursor. A duplicated start may
        // re-arm it, but must never overwrite an in-flight checkpoint.
        if new || replay.failures >= MAX_RETRIES {
            replay.failures = 0;
            replay.error = None;
            storage.put(storage_key, &replay).await?;
        }
        storage.set_alarm(TICK_MS).await?;
    }
    json_answer(200, progress(&replay))
}

pub(crate) async fn alarm(env: &Env, storage: Storage) -> Result<bool> {
    let storage_key = storage_key(env);
    let Some(mut replay) = storage.get::<Replay>(storage_key).await? else {
        return Ok(false);
    };
    if replay.complete || replay.ticks >= MAX_TICKS || replay.failures >= MAX_RETRIES {
        return Ok(true);
    }
    // Persist progress before scheduling again. Re-delivery from an interrupted attempt
    // uses the same cursor and writes the same idempotent projection rows.
    let attempt = match store::catalog_capacity_issue(env).await {
        Ok(Some(reason)) => {
            replay.failures = MAX_RETRIES;
            replay.error = Some(reason);
            storage.put(storage_key, &replay).await?;
            return Ok(true);
        }
        Ok(None) => {
            replay.ticks += 1;
            step(env, &mut replay).await
        }
        Err(error) => Err(error),
    };
    match attempt {
        Ok(()) => {
            replay.failures = 0;
            replay.error = None;
        }
        Err(error) => {
            replay.failures += 1;
            replay.error = Some(error.to_string());
        }
    }
    storage.put(storage_key, &replay).await?;
    if !replay.complete && replay.ticks < MAX_TICKS && replay.failures < MAX_RETRIES {
        storage.set_alarm(TICK_MS << replay.failures).await?;
    }
    Ok(true)
}

async fn discover(env: &Env, bucket: &Bucket, replay: &mut Replay) -> Result<()> {
    let list = bucket.list().prefix(PREFIX).limit(32);
    let page = if let Some(after) = &replay.after {
        list.start_after(after)
    } else {
        list
    }
    .execute()
    .await?;
    for item in page.objects() {
        let key = item.key();
        if replay.after.as_ref().is_some_and(|after| after >= &key) {
            return Err(fail("historical manifest list did not advance"));
        }
        let Some((run, _)) = history::part_of(&key) else {
            replay.after = Some(key);
            continue;
        };
        let job = browse_run::object_json::<JobIdentity>(bucket, manifest::job_key(run)).await?;
        let instance = env.var("INSTANCE")?.to_string();
        let Some(job) = job
            .filter(|job| job.run == run && job.instance == instance && item.size() <= MAX_CONTROL)
        else {
            replay.skipped_parts += 1;
            replay.after = Some(key);
            continue;
        };
        replay.active = Some(Part {
            key,
            etag: item.etag(),
            size: item.size(),
            offset: 0,
            line: 0,
            invalid: 0,
            omitted: 0,
            dry_run: job.dry_run,
        });
        return Ok(());
    }
    if !page.truncated() {
        replay.complete = true;
    }
    Ok(())
}

async fn step(env: &Env, replay: &mut Replay) -> Result<()> {
    if !browse_run::ready(env).await? {
        return Err(fail("Data history migration is not ready"));
    }
    let bucket = env.bucket("DATA")?;
    if replay.active.is_none() {
        discover(env, &bucket, replay).await?;
    }
    let Some(part) = replay.active.as_mut() else {
        return Ok(());
    };
    let Some((run, seq)) = history::part_of(&part.key) else {
        return Err(fail("invalid historical part"));
    };
    let count = RANGE_BYTES.min(part.size.saturating_sub(part.offset));
    let mut bytes = Vec::new();
    if count > 0 {
        let Some(object) = bucket
            .get(&part.key)
            .only_if(Conditional {
                etag_matches: Some(part.etag.clone()),
                ..Default::default()
            })
            .range(Range::OffsetWithLength {
                offset: part.offset,
                length: count,
            })
            .execute()
            .await?
            .filter(|object| object.etag() == part.etag)
        else {
            return Err(fail("historical manifest part changed"));
        };
        let body = object
            .body()
            .ok_or_else(|| fail("historical manifest changed"))?;
        bytes = body.bytes().await?;
        if bytes.len() as u64 != count {
            return Err(fail("historical manifest range was incomplete"));
        }
    }
    let (frames, consumed) = history::replay_frame(&bytes, part.offset + count == part.size);
    if count > 0 && consumed == 0 {
        return Err(fail("historical manifest line exceeds the replay limit"));
    }
    let mut typed = Vec::with_capacity(frames.len());
    let mut rows = Vec::with_capacity(frames.len());
    let mut invalid = 0;
    let mut offset = part.offset;
    for (i, raw) in frames.iter().enumerate() {
        match serde_json::from_slice::<ManifestLine>(raw) {
            Ok(line) => {
                rows.push(history::indexed_entry(
                    Cursor {
                        part: seq,
                        line: part.line + i,
                    },
                    &line,
                    part.dry_run,
                    offset,
                    raw.len(),
                ));
                typed.push(line);
            }
            Err(_) => invalid += 1,
        }
        // replay_frame strips the LF separator, not CR or other whitespace.
        offset += raw.len() as u64 + 1;
    }
    let (mut statements, omitted) = browse::project_lines(&typed, part.dry_run);
    statements.extend(history::indexed_entries(run, seq, &rows));
    let finished = part.offset + consumed as u64 == part.size;
    if finished {
        statements.push(browse::mark_part(
            &part.key,
            part.omitted + omitted + part.invalid + invalid,
        ));
        statements.push(history::mark_part(
            run,
            seq,
            part.line + frames.len(),
            part.invalid + invalid,
        ));
    }
    browse_run::apply_statements(env, statements).await?;
    part.offset += consumed as u64;
    part.line += frames.len();
    part.invalid += invalid;
    part.omitted += omitted;
    replay.lines += frames.len() as u64;
    replay.invalid += invalid as u64;
    replay.omitted += omitted as u64;
    if finished {
        replay.parts += 1;
        replay.after = Some(part.key.clone());
        replay.active = None;
    }
    Ok(())
}
