//! An owner-approved page of retained messages, re-extracted in bounded alarms.

use std::time::Duration;

use pigeon_email::{ContentRef, Source};
use pigeon_ingest::{
    datastore::{self, SOURCE_EMAIL_ROUTING},
    index::Statement,
    mail_backfill::valid_reparse_cursor,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Bucket, Conditional, Env, Range, Response, Result, Storage};

use crate::{fail, json_answer, mail, mail_large::Staged, managed_dest::head_of, store};

const KEY: &str = "mail-reparse";
const PAGE: u64 = 4;
const RETRIES: u8 = 8;

#[derive(Deserialize, Serialize)]
struct Run {
    id: String,
    after: Option<String>,
    current: Option<Active>,
    examined: u64,
    reparsed: u64,
    still_failed: u64,
    missing: u64,
    mismatched: u64,
    over_limit: u64,
    tries: u8,
    reason: Option<String>,
    done: bool,
    has_more: bool,
}

#[derive(Deserialize, Serialize)]
struct Active {
    content: ContentRef,
    etag: String,
    source: Source,
    staged: Staged,
    parsed: Option<bool>,
}

impl Run {
    fn public(&self) -> Value {
        json!({
            "run": self.id,
            "state": match (self.done, self.reason.as_deref()) {
                (true, Some(_)) => "failed",
                (true, None) => "done",
                (false, Some("capacity")) => "waiting_for_capacity",
                (false, Some(_)) if self.tries >= RETRIES => "cleaning_up",
                (false, Some(_)) => "retrying",
                (false, None) => "running",
            },
            "reason": self.reason,
            "examined": self.examined,
            "reparsed": self.reparsed,
            "still_failed": self.still_failed,
            "missing": self.missing,
            "mismatched": self.mismatched,
            "over_limit": self.over_limit,
            "next": self.after.as_ref().filter(|_| self.done && self.has_more),
        })
    }

    fn pass(&mut self, id: String) {
        self.after = Some(id);
        self.examined += 1;
    }
}

pub(crate) async fn start(storage: Storage, id: String, after: Option<String>) -> Result<Response> {
    if after.as_deref().is_some_and(|id| !valid_reparse_cursor(id)) {
        return Response::error("invalid mail reparse cursor", 400);
    }
    let run = if let Some(run) = storage.get::<Run>(KEY).await? {
        if !run.done {
            storage.set_alarm(Duration::from_secs(1)).await?;
        }
        run
    } else {
        let run = Run {
            id,
            after,
            current: None,
            examined: 0,
            reparsed: 0,
            still_failed: 0,
            missing: 0,
            mismatched: 0,
            over_limit: 0,
            tries: 0,
            reason: None,
            done: false,
            has_more: false,
        };
        storage.set_alarm(Duration::from_secs(1)).await?;
        storage.put(KEY, &run).await?;
        run
    };
    json_answer(202, run.public())
}

pub(crate) async fn status(storage: Storage, id: &str) -> Result<Response> {
    let Some(run) = storage.get::<Run>(KEY).await?.filter(|run| run.id == id) else {
        return Response::error("no such mail reparse run", 404);
    };
    json_answer(200, run.public())
}

async fn next_item(env: &Env, run: &Run) -> Result<Option<(String, u64)>> {
    let rows = store::rows(
        env,
        &Statement {
            sql: "SELECT item_id, size FROM items WHERE status = 'failed' \
                  AND media_type = 'message/rfc822' AND item_id > ? \
                  ORDER BY item_id LIMIT 1"
                .into(),
            params: vec![json!(run.after.as_deref().unwrap_or_default())],
        },
    )
    .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let id = row["item_id"]
        .as_str()
        .filter(|id| valid_reparse_cursor(id))
        .ok_or_else(|| fail("invalid retained mail digest"))?;
    let size = row["size"]
        .as_u64()
        .ok_or_else(|| fail("invalid retained mail size"))?;
    Ok(Some((id.into(), size)))
}

async fn source(env: &Env, id: &str) -> Result<Option<Source>> {
    let rows = store::rows(
        env,
        &Statement {
            sql: "SELECT source, locator, extra FROM sightings WHERE item_id = ? \
                  AND source IN ('email_routing', 'imap', 'proton_export') \
                  ORDER BY source, locator LIMIT 1"
                .into(),
            params: vec![json!(id)],
        },
    )
    .await?;
    let Some(sighting) = rows.first() else {
        return Ok(None);
    };
    if sighting["source"] == SOURCE_EMAIL_ROUTING {
        return Ok(Some(Source::EmailRouting {
            // Older receipts retain only the recipient, which is the envelope value the
            // parser uses to restore the delivered_to list.
            envelope_from: String::new(),
            envelope_to: sighting["locator"].as_str().unwrap_or_default().into(),
        }));
    }
    let source = serde_json::from_value(datastore::json_text(&sighting["extra"]))?;
    Ok(Some(source))
}

async fn select(env: &Env, run: &mut Run) -> Result<()> {
    let Some((id, size)) = next_item(env, run).await? else {
        run.done = true;
        return Ok(());
    };
    if run.examined >= PAGE {
        run.has_more = true;
        run.done = true;
        return Ok(());
    }
    let content = ContentRef {
        sha256: id.clone(),
        size,
    };
    let Some(staged) = Staged::held(
        datastore::sha256_hex(format!("{}:{id}", run.id).as_bytes()),
        content.clone(),
    ) else {
        run.pass(id);
        run.over_limit += 1;
        return Ok(());
    };
    let Some(raw) = env.bucket("DATA")?.head(content.key()).await? else {
        run.pass(id);
        run.missing += 1;
        return Ok(());
    };
    if !head_of(&raw)?.matches_bytes(size, &id, None) {
        run.pass(id);
        run.mismatched += 1;
        return Ok(());
    }
    let Some(source) = source(env, &id).await? else {
        run.pass(id);
        run.missing += 1;
        return Ok(());
    };
    run.current = Some(Active {
        content,
        etag: raw.etag(),
        source,
        staged,
        parsed: None,
    });
    Ok(())
}

async fn read(bucket: &Bucket, key: &str, etag: &str, offset: u64, length: u64) -> Result<Vec<u8>> {
    let object = bucket
        .get(key)
        .range(Range::OffsetWithLength { offset, length })
        .only_if(Conditional {
            etag_matches: Some(etag.into()),
            ..Default::default()
        })
        .execute()
        .await?;
    let body = object
        .as_ref()
        .and_then(worker::Object::body)
        .ok_or_else(|| fail("retained mail changed during reparse"))?;
    let bytes = body.bytes().await?;
    if bytes.len() as u64 != length {
        return Err(fail("retained mail range has a different size"));
    }
    Ok(bytes)
}

async fn advance(env: &Env, run: &mut Run) -> Result<()> {
    let Some(active) = run.current.as_mut() else {
        return select(env, run).await;
    };
    if let Some(success) = active.parsed {
        if active.staged.cleanup_step(env).await? {
            let id = active.content.sha256.clone();
            run.current = None;
            run.pass(id);
            if success {
                run.reparsed += 1;
            } else {
                run.still_failed += 1;
            }
        }
        return Ok(());
    }
    let bucket = env.bucket("DATA")?;
    let key = active.content.key();
    let etag = &active.etag;
    let prepared = active
        .staged
        .finish_parse(env, active.source.clone(), false, async |offset, length| {
            read(&bucket, &key, etag, offset, length).await
        })
        .await?;
    if let Some(parsed) = prepared {
        let runtime = store::Runtime::new(env);
        active.parsed = Some(
            mail::reparse_prepared(&runtime, &active.content, parsed, &store::now_rfc3339())
                .await
                .map_err(fail)?,
        );
    }
    Ok(())
}

async fn abort(env: &Env, run: &mut Run) -> u64 {
    let Some(active) = &mut run.current else {
        run.done = true;
        return 1;
    };
    match active.staged.cleanup_step(env).await {
        Ok(true) => {
            run.current = None;
            run.done = true;
            1
        }
        Ok(false) => {
            run.tries = RETRIES;
            1
        }
        Err(_) => {
            run.tries += 1;
            if run.tries >= RETRIES * 2 {
                run.reason = Some("cleanup_incomplete".into());
                run.done = true;
            }
            1_u64 << (run.tries - RETRIES)
        }
    }
}

pub(crate) async fn alarm(env: &Env, storage: Storage) -> Result<bool> {
    let Some(mut run) = storage.get::<Run>(KEY).await? else {
        return Ok(false);
    };
    if run.done {
        return Ok(true);
    }
    // Recover if an alarm ends between an external write and its durable checkpoint.
    storage.set_alarm(Duration::from_secs(120)).await?;
    let delay = if run.tries >= RETRIES {
        abort(env, &mut run).await
    } else {
        step_or_retry(env, &storage, &mut run).await?
    };
    storage.put(KEY, &run).await?;
    if run.done {
        storage.delete_alarm().await?;
    } else {
        storage.set_alarm(Duration::from_secs(delay)).await?;
    }
    Ok(true)
}

async fn step_or_retry(env: &Env, storage: &Storage, run: &mut Run) -> Result<u64> {
    let delay = match store::mail_capacity_issue(env).await {
        Ok(Some(_)) => {
            run.reason = Some("capacity".into());
            1_800
        }
        Ok(None) if advance(env, run).await.is_ok() => {
            run.tries = 0;
            run.reason = None;
            1
        }
        _ => {
            // A failed parser step may already have mutated its in-memory state. Replay
            // the last durable state instead of persisting a partial attempt.
            *run = storage
                .get::<Run>(KEY)
                .await?
                .ok_or_else(|| fail("missing reparse run"))?;
            run.tries += 1;
            run.reason = Some("retained_mail_io".into());
            if run.tries >= RETRIES {
                run.has_more = true;
                1
            } else {
                1_u64 << run.tries
            }
        }
    };
    Ok(delay)
}
