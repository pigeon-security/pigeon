//! Signed `POST /data/archive-delete` (docs/plans/data-delete-archives.md): review a run's
//! archive blobs for deletion, rebuild its evidence projection, or delete an approved plan's
//! blobs. The rule and the statements are `pigeon_ingest::archive_delete`'s; this file moves
//! rows and objects. Logs carry counts only, never a name, path or hash.

use pigeon_ingest::archive_delete::{self as rule, Op, Projection, Store};
use pigeon_ingest::index::Statement;
use pigeon_ingest::manifest::{self, Checkpoint, JobSpec, Report, Status};
use serde_json::{Value, json};
use std::cell::Cell;
use worker::{Env, Request, Response, Result, console_log};

use crate::browse_run::object_json;
use crate::{json_answer, now_ms};

/// D1 and the data bucket.
struct Bound<'a> {
    env: &'a Env,
    remaining_queries: Cell<usize>,
}

impl Bound<'_> {
    fn reserve_queries(&self, n: usize) -> std::result::Result<(), String> {
        let remaining = self.remaining_queries.get().checked_sub(n).ok_or_else(|| {
            "The archive review reached its D1 query limit. Reduce the page size; retry an interrupted approved deletion to resume it.".to_string()
        })?;
        self.remaining_queries.set(remaining);
        Ok(())
    }
}

impl Store for Bound<'_> {
    async fn rows(&self, s: &Statement) -> std::result::Result<Vec<Value>, String> {
        self.reserve_queries(1)?;
        crate::store::rows(self.env, s)
            .await
            .map_err(|e| format!("The main D1 could not be read: {e}"))
    }

    async fn catalog_rows(&self, s: &Statement) -> std::result::Result<Vec<Value>, String> {
        self.reserve_queries(1)?;
        crate::store::catalog_rows(self.env, s)
            .await
            .map_err(|e| format!("The catalog D1 could not be read: {e}"))
    }

    async fn batch(&self, s: Vec<Statement>) -> std::result::Result<(), String> {
        self.reserve_queries(s.len())?;
        crate::store::batch(self.env, s)
            .await
            .map_err(|e| format!("The main D1 could not be written: {e}"))
    }

    async fn head(&self, key: &str) -> std::result::Result<Option<(u64, Option<String>)>, String> {
        let bucket = self
            .env
            .bucket("DATA")
            .map_err(|_| "no data bucket".to_string())?;
        let Some(object) = bucket
            .head(key)
            .await
            .map_err(|_| "the object could not be read".to_string())?
        else {
            return Ok(None);
        };
        let fields = object
            .custom_metadata()
            .map_err(|_| "the object could not be read".to_string())?;
        Ok(Some((object.size(), fields.get("sha256").cloned())))
    }

    async fn delete(&self, key: &str) -> std::result::Result<(), String> {
        self.env
            .bucket("DATA")
            .map_err(|_| "no data bucket".to_string())?
            .delete(key)
            .await
            .map_err(|_| "the object could not be deleted".to_string())
    }
}

/// Whether the main D1 fence is installed, including on workers upgraded from 0010.
pub(crate) async fn ready(env: &Env) -> Result<bool> {
    crate::store::rows(
        env,
        &Statement {
            sql: "SELECT 1 FROM migrations WHERE id IN (?, ?)".into(),
            params: vec![json!(rule::STATE_MIGRATION), json!(rule::MIGRATION)],
        },
    )
    .await
    .map(|rows| !rows.is_empty())
}

async fn evidence_ready(env: &Env) -> Result<bool> {
    if env.d1("CATALOG").is_err() {
        return Ok(false);
    }
    crate::store::catalog_rows(
        env,
        &Statement {
            sql: "SELECT 1 FROM migrations WHERE id = ?".into(),
            params: vec![json!(rule::EVIDENCE_MIGRATION)],
        },
    )
    .await
    .map(|rows| !rows.is_empty())
}

fn unavailable(detail: impl std::fmt::Display) -> Result<Response> {
    json_answer(503, json!({"error": detail.to_string()}))
}

/// The run's control objects and the projection's coverage of its parts.
async fn run_facts(env: &Env, run: &str) -> Result<rule::RunFacts> {
    let bucket = env.bucket("DATA")?;
    let checkpoint = object_json::<Checkpoint>(&bucket, manifest::checkpoint_key(run)).await?;
    let facts = rule::RunFacts {
        instance: env.var("INSTANCE")?.to_string(),
        run: run.to_string(),
        job: object_json::<JobSpec>(&bucket, manifest::job_key(run)).await?,
        status: object_json::<Status>(&bucket, manifest::status_key(run)).await?,
        report: object_json::<Report>(&bucket, manifest::report_key(run)).await?,
        projected: 0,
        invalid: 0,
        checkpoint,
    };
    let seq = facts.checkpoint.as_ref().map_or(0, |c| c.seq);
    let rows = crate::store::catalog_rows(env, &rule::projected_parts(run, seq)).await?;
    Ok(rule::with_projection(facts, &rows))
}

/// Projects one indexed manifest part, for a live run that does not keep archives. Called after
/// the part's index batch, so its blob rows are there.
pub(crate) async fn live_part(
    env: &Env,
    key: &str,
    lines: &[manifest::ManifestLine],
    invalid: usize,
) -> Result<()> {
    let Some((run, part)) = pigeon_ingest::browse_run::part_of(key) else {
        return Ok(());
    };
    let bucket = env.bucket("DATA")?;
    let Some(job) = object_json::<JobSpec>(&bucket, manifest::job_key(run))
        .await?
        .filter(|job| job.run == run)
    else {
        return Ok(());
    };
    if !rule::projects(&job) {
        return Ok(());
    }
    if !evidence_ready(env).await? {
        return Ok(());
    }
    if let Some(message) = crate::store::catalog_capacity_issue(env).await? {
        console_log!("archive evidence live projection paused: {message}");
        return Ok(());
    }
    crate::store::catalog_batch(
        env,
        rule::project_part(run, u64::from(part), lines, invalid, Projection::Live),
    )
    .await
}

/// Rebuilds the projection of up to [`rule::PROJECT_PARTS`] parts of a run from `part`.
async fn project(env: &Env, args: rule::Project) -> Result<Response> {
    if !pigeon_ingest::container_job::valid_run(&args.run) {
        return json_answer(400, json!({"error": "Invalid run."}));
    }
    let bucket = env.bucket("DATA")?;
    let instance = env.var("INSTANCE")?.to_string();
    let Some(job) = object_json::<JobSpec>(&bucket, manifest::job_key(&args.run))
        .await?
        .filter(|job| job.run == args.run && job.instance == instance)
    else {
        return json_answer(
            404,
            json!({"error": "No ingest run of this instance has that id."}),
        );
    };
    if !rule::projects(&job) {
        return json_answer(
            409,
            json!({"error": "Only a live run that does not keep archives proves archives redundant."}),
        );
    }
    let Some(checkpoint) = object_json::<Checkpoint>(&bucket, manifest::checkpoint_key(&args.run))
        .await?
        .filter(|c| c.inside.is_none() && c.seq > 0)
    else {
        return json_answer(
            409,
            json!({"error": "The run has no complete manifest checkpoint."}),
        );
    };
    let Some(status) = object_json::<Status>(&bucket, manifest::status_key(&args.run)).await?
    else {
        return json_answer(409, json!({"error": "The run has no status yet."}));
    };
    if status.run != args.run || status.state != manifest::RunState::Done {
        return json_answer(
            409,
            json!({"error": "Finish the run before rebuilding its evidence."}),
        );
    }
    let seq = checkpoint.seq;
    let Some(end) = seq.checked_mul(2) else {
        return json_answer(409, json!({"error": "The manifest has too many parts."}));
    };
    let mut cursor = args.part;
    let mut done = 0;
    let mut paused = None;
    while done < rule::PROJECT_PARTS && cursor < end {
        match crate::store::catalog_capacity_issue(env).await {
            Ok(Some(message)) => {
                paused = Some(message);
                break;
            }
            Ok(None) => {}
            Err(e) => return unavailable(format!("The catalog D1 size could not be read: {e}")),
        }
        let (mode, part) = if cursor < seq {
            (Projection::Discover, cursor)
        } else {
            if done == 0 || cursor == seq {
                match crate::store::catalog_rows(env, &rule::discovered_parts(&args.run, seq)).await
                {
                    Ok(rows)
                        if rows.first().and_then(|r| r["discovered"].as_u64()) == Some(seq) => {}
                    Ok(_) => {
                        return json_answer(
                            409,
                            json!({"error": "Archive discovery is incomplete. Restart the rebuild at part 0."}),
                        );
                    }
                    Err(e) => return unavailable(format!("The catalog D1 could not be read: {e}")),
                }
            }
            (Projection::Members, cursor - seq)
        };
        let key = manifest::part_key(&args.run, part);
        let Some(object) = bucket.get(&key).execute().await? else {
            return json_answer(
                409,
                json!({"error": format!("Manifest part {part} is missing.")}),
            );
        };
        if object.size() > pigeon_ingest::managed_destination::MAX_CONTROL {
            return json_answer(
                413,
                json!({"error": "A manifest part exceeds the rebuild limit."}),
            );
        }
        let Some(body) = object.body() else {
            return json_answer(
                409,
                json!({"error": format!("Manifest part {part} has no body.")}),
            );
        };
        let (lines, invalid) = crate::parse_lines(&body.text().await?);
        if let Err(e) = crate::store::catalog_batch(
            env,
            rule::project_part(&args.run, part, &lines, invalid, mode),
        )
        .await
        {
            return unavailable(format!(
                "The catalog D1 could not write archive evidence: {e}"
            ));
        }
        cursor += 1;
        done += 1;
    }
    console_log!("archive evidence: {done} parts processed");
    json_answer(
        200,
        json!({
            "run": args.run,
            "projected_parts": cursor.min(end).saturating_sub(seq).saturating_sub(args.part.saturating_sub(seq)),
            "processed_parts": done,
            "phase": if cursor < seq { "discover" } else { "members" },
            "checkpoint_parts": seq,
            "next_part": (cursor < end).then_some(cursor),
            "state": if paused.is_some() { "paused" } else if cursor < end { "running" } else { "done" },
            "reason": paused,
        }),
    )
}

pub(crate) async fn fetch(env: &Env, req: &mut Request) -> Result<Response> {
    let Some(input) = crate::browse::signed(env, req, rule::PATH).await? else {
        return Response::empty().map(|r| r.with_status(404));
    };
    let Ok(request) = serde_json::from_slice::<rule::Request>(&input) else {
        return json_answer(400, json!({"error": "Invalid archive deletion request."}));
    };
    if !request.valid_for(&env.var("INSTANCE")?.to_string()) {
        return Response::empty().map(|r| r.with_status(404));
    }
    let state_ready = match ready(env).await {
        Ok(ready) => ready,
        Err(e) => return unavailable(format!("The main D1 could not be read: {e}")),
    };
    if !state_ready || !crate::index_ready(env).await {
        return json_answer(
            409,
            json!({"error": "The archive deletion migration is not applied; approve the instance's current Data Worker plan."}),
        );
    }
    if !matches!(request.op, Op::Apply) {
        match evidence_ready(env).await {
            Ok(true) => {}
            Ok(false) => {
                return json_answer(
                    409,
                    json!({"error": "The archive evidence catalog is not ready; approve the instance's current Data Worker plan."}),
                );
            }
            Err(e) => return unavailable(format!("The catalog D1 could not be read: {e}")),
        }
    }
    // Reserve room for routing and readiness queries outside the rule, under D1's paid limit.
    let store = Bound {
        env,
        remaining_queries: Cell::new(800),
    };
    match request.op {
        Op::Review => {
            let Ok(args) = serde_json::from_value::<rule::Review>(request.arguments) else {
                return json_answer(400, json!({"error": "Invalid review arguments."}));
            };
            if !args.valid() {
                return json_answer(400, json!({"error": "Invalid review arguments."}));
            }
            let facts = match run_facts(env, &args.run).await {
                Ok(facts) => facts,
                Err(e) => return unavailable(format!("Archive evidence could not be read: {e}")),
            };
            match rule::review(&store, &facts, &args).await {
                Ok(answer) => {
                    console_log!(
                        "archive review: {} eligible, {} refused",
                        answer["eligible"].as_array().map_or(0, Vec::len),
                        answer["refused"].as_array().map_or(0, Vec::len)
                    );
                    json_answer(200, answer)
                }
                Err(e) => unavailable(e),
            }
        }
        Op::Project => {
            let Ok(args) = serde_json::from_value::<rule::Project>(request.arguments) else {
                return json_answer(400, json!({"error": "Invalid rebuild arguments."}));
            };
            project(env, args).await
        }
        Op::Apply => {
            let Ok(args) = serde_json::from_value::<rule::Apply>(request.arguments) else {
                return json_answer(400, json!({"error": "Invalid deletion arguments."}));
            };
            if !args.valid() {
                return json_answer(400, json!({"error": "Invalid deletion arguments."}));
            }
            // Durable jobs can finish already fenced objects even if the catalog is rebuilding
            // or unavailable. Without current facts no fresh deletion can begin.
            let instance = env.var("INSTANCE")?.to_string();
            let now = now_ms();
            let answer = match run_facts(env, &args.run).await {
                Ok(facts) => rule::apply(&store, &facts, &args, now).await,
                Err(e) => {
                    rule::resume(
                        &store,
                        &instance,
                        format!("Archive evidence could not be read: {e}"),
                        &args,
                        now,
                    )
                    .await
                }
            };
            match answer {
                Ok(answer) => {
                    let n = |state: &str| {
                        answer["outcomes"]
                            .as_array()
                            .map_or(0, |o| o.iter().filter(|x| x["outcome"] == state).count())
                    };
                    console_log!(
                        "archive deletion: {} deleted, {} already deleted, {} refused",
                        n("deleted"),
                        n("already_deleted"),
                        n("refused")
                    );
                    json_answer(200, answer)
                }
                Err(why) => json_answer(409, json!({"error": why.detail, "reason": why.reason})),
            }
        }
    }
}
