//! The main Data D1's legacy catalog drains in alarms on a reserved instance-local object.

use std::{collections::BTreeSet, time::Duration};

use pigeon_ingest::{
    catalog_cleanup::{Admission, State, Status, admit_start},
    datastore::{self, CatalogCleanupProgress, CatalogCleanupTick, PacedD1},
    index::Statement,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{
    Env, Response, Result, Storage,
    js_sys::{Object, Reflect},
    serde_wasm_bindgen,
    wasm_bindgen::JsValue,
};

use crate::{fail, json_answer, now_ms, store};

/// Outside the ingest run ID alphabet. No ingest or backfill shares this object's alarm.
pub(crate) const JOB: &str = "_catalog-cleanup-v1";
pub(crate) const INTERNAL_PATH: &str = "/catalog-cleanup";
const CURRENT_KEY: &str = "current";
const TICK_MS: i64 = 2_000;
const DELETION_POLL_MS: i64 = 30_000;
const MAX_RETRIES: u32 = 6;
const MAX_BATCHES: usize = 24;
const WORK_MS: i64 = 20_000;
const RELEASE_RESERVE_MS: i64 = 8_000;
const WATCHDOG_MS: i64 = 60_000;

#[derive(Deserialize, Serialize)]
struct Job {
    operation_id: String,
    tables: Vec<String>,
    dropped: usize,
    batches_done: usize,
    state: State,
    failures: u32,
    last_error: Option<String>,
    started_ms: i64,
    updated_ms: i64,
}

impl Job {
    fn key(operation_id: &str) -> String {
        format!("operation/{operation_id}")
    }

    fn status(&self) -> Status {
        let remaining = &self.tables[self.dropped..];
        Status {
            state: self.state,
            operation_id: Some(self.operation_id.clone()),
            current_table: remaining.first().cloned(),
            tables_left: remaining.to_vec(),
            batches_done: self.batches_done,
            last_error: self.last_error.clone(),
            started_ms: Some(self.started_ms),
            updated_ms: Some(self.updated_ms),
        }
    }

    fn active(&self) -> bool {
        self.state.active()
    }
}

async fn current(storage: &Storage) -> Result<Option<Job>> {
    let Some(operation_id) = storage.get::<String>(CURRENT_KEY).await? else {
        return Ok(None);
    };
    storage
        .get(&Job::key(&operation_id))
        .await?
        .map(Some)
        .ok_or_else(|| fail("current catalog cleanup record is missing"))
}

fn valid_operation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) async fn status(storage: Storage, operation_id: Option<&str>) -> Result<Response> {
    let job = match operation_id {
        Some(id) if valid_operation_id(id) => storage.get::<Job>(&Job::key(id)).await?,
        Some(_) => return json_answer(400, json!({"error":"invalid catalog cleanup approval"})),
        None => current(&storage).await?,
    };
    let status = job.map_or_else(Status::default, |job| job.status());
    Response::from_json(&status)
}

/// Only the signed Worker route can reach the command; the object serializes starts and alarms.
pub(crate) async fn start(
    env: &Env,
    storage: Storage,
    operation_id: String,
    tables: Vec<String>,
) -> Result<Response> {
    if !valid_operation_id(&operation_id)
        || tables.is_empty()
        || tables
            .iter()
            .any(|table| !datastore::LEGACY_CATALOG_TABLES.contains(&table.as_str()))
        || tables.iter().collect::<BTreeSet<_>>().len() != tables.len()
    {
        return json_answer(400, json!({"error":"invalid catalog cleanup approval"}));
    }
    let key = Job::key(&operation_id);
    let recorded = storage.get::<Job>(&key).await?;
    let current_state = if recorded.is_none() {
        current(&storage)
            .await?
            .map_or(State::Idle, |job| job.state)
    } else {
        State::Idle
    };
    match admit_start(
        &tables,
        recorded.as_ref().map(|job| (job.tables.as_slice(), job)),
        current_state,
    ) {
        Admission::Start => {}
        Admission::Replay(job) => return Response::from_json(&job.status()),
        Admission::ApprovalMismatch => {
            return json_answer(
                409,
                json!({"error":"approval already names another table list"}),
            );
        }
        Admission::AlreadyRunning => {
            return json_answer(409, json!({"error":"catalog cleanup is already running"}));
        }
    }
    // Never start on an old single-database Worker or use the catalog binding as the target.
    if !store::has_catalog(env) || env.d1("DB").is_err() {
        return json_answer(
            409,
            json!({"error":"catalog cleanup requires Data D1 cutover"}),
        );
    }
    let now = now_ms();
    let job = Job {
        operation_id,
        tables,
        dropped: 0,
        batches_done: 0,
        state: State::Running,
        failures: 0,
        last_error: None,
        started_ms: now,
        updated_ms: now,
    };
    // Schedule before publishing the job. The alarm shares the start lock and can observe only
    // the atomically committed pointer and approval record. A failed start can be retried.
    storage.set_alarm(TICK_MS).await?;
    let updates = Object::new();
    Reflect::set(
        &updates,
        &JsValue::from_str(CURRENT_KEY),
        &JsValue::from_str(&job.operation_id),
    )?;
    let record = serde_wasm_bindgen::to_value(&job).map_err(|error| fail(error.to_string()))?;
    Reflect::set(&updates, &JsValue::from_str(&key), &record)?;
    storage.put_multiple_raw(updates).await?;
    Response::from_json(&job.status())
}

pub(crate) async fn alarm(env: &Env, storage: Storage) -> Result<()> {
    let Some(mut job) = current(&storage).await?.filter(Job::active) else {
        return storage.delete_alarm().await;
    };
    // Recover if the object is interrupted after a D1 statement or before saving the next alarm.
    storage.set_alarm(WATCHDOG_MS).await?;
    let work_until = now_ms() + WORK_MS;
    let db = MainD1 {
        env,
        retry_until: work_until + RELEASE_RESERVE_MS,
    };
    let mut progress = CatalogCleanupProgress::default();
    let outcome = if !store::has_catalog(env) || env.d1("DB").is_err() {
        Err("Data D1 cutover bindings are unavailable.".into())
    } else {
        datastore::catalog_cleanup_tick(
            &db,
            &job.tables[job.dropped..],
            MAX_BATCHES,
            || now_ms() < work_until,
            &mut progress,
        )
        .await
    };

    job.dropped += progress.tables_dropped;
    job.batches_done += progress.batches_done;
    job.updated_ms = now_ms();
    match outcome {
        Ok(outcome) => {
            job.failures = 0;
            job.last_error = None;
            job.state = match outcome {
                CatalogCleanupTick::Drained => State::Done,
                CatalogCleanupTick::More => State::Running,
                CatalogCleanupTick::PausedForDeletion => State::PausedForDeletion,
            };
        }
        Err(reason) => {
            job.failures += 1;
            job.last_error = Some(cleanup_error(&reason).into());
            job.state = if job.failures >= MAX_RETRIES {
                State::Failed
            } else {
                State::Running
            };
        }
    }
    storage.put(&Job::key(&job.operation_id), &job).await?;
    match job.state {
        State::Running => storage.set_alarm(TICK_MS << job.failures.min(4)).await,
        State::PausedForDeletion => storage.set_alarm(DELETION_POLL_MS).await,
        State::Done | State::Failed | State::Idle => storage.delete_alarm().await,
    }
}

fn cleanup_error(reason: &str) -> &'static str {
    if reason.contains("Could not release the archive maintenance trigger") {
        "Could not confirm release of the archive maintenance trigger."
    } else if datastore::d1_busy(reason) {
        "Data D1 is busy. The cleanup could not complete this tick."
    } else {
        match reason {
            "Data D1 cutover bindings are unavailable." => {
                "Data D1 cutover bindings are unavailable."
            }
            "D1 did not install the archive maintenance trigger." => {
                "Could not confirm installation of the archive maintenance trigger."
            }
            "The approved catalog cleanup names an unexpected table or key."
            | "D1 did not confirm a primary key column name." => {
                "The legacy catalog schema did not match the approved cleanup."
            }
            _ => "A Data D1 query failed during catalog cleanup.",
        }
    }
}

pub(crate) async fn fetch(env: &Env, req: &mut worker::Request) -> Result<Response> {
    let body = match crate::signed_body(req, env).await? {
        Ok(body) => body,
        Err(denied) => return Ok(denied),
    };
    if body.len() > 4096 {
        return json_answer(400, json!({"error":"invalid catalog cleanup request"}));
    }
    crate::to_job(env, JOB, INTERNAL_PATH, body).await
}

struct MainD1<'a> {
    env: &'a Env,
    retry_until: i64,
}

impl PacedD1 for MainD1<'_> {
    async fn query(&self, statement: &Statement) -> std::result::Result<Vec<Value>, String> {
        store::rows(self.env, statement)
            .await
            .map_err(|error| error.to_string())
    }

    async fn pause(&self, ms: u64) {
        worker::Delay::from(Duration::from_millis(ms)).await;
    }

    fn can_retry(&self, delay_ms: u64) -> bool {
        now_ms() + (delay_ms as i64) < self.retry_until
    }
}
