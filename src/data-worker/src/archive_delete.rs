//! Signed `POST /data/archive-delete` (docs/plans/data-delete-archives.md): review a run's
//! archive blobs for deletion, rebuild its evidence projection, or delete an approved plan's
//! blobs. The rule and the statements are `pigeon_ingest::archive_delete`'s; this file moves
//! rows and objects. Logs carry counts only, never a name, path or hash.

use pigeon_ingest::archive_delete::{self as rule, Op, Store};
use pigeon_ingest::index::Statement;
use pigeon_ingest::manifest::{self, Checkpoint, JobSpec, Report, Status};
use serde_json::{Value, json};
use worker::{Env, Request, Response, Result, console_log};

use crate::browse_run::object_json;
use crate::{json_answer, now_ms};

/// D1 and the data bucket.
struct Bound<'a> {
    env: &'a Env,
}

impl Store for Bound<'_> {
    async fn rows(&self, s: &Statement) -> std::result::Result<Vec<Value>, String> {
        crate::store::rows(self.env, s)
            .await
            .map_err(|_| "the index could not be read".to_string())
    }

    async fn batch(&self, s: Vec<Statement>) -> std::result::Result<(), String> {
        crate::store::batch(self.env, s)
            .await
            .map_err(|_| "the index could not be written".to_string())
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

/// Whether migration [`rule::MIGRATION`] is applied.
pub(crate) async fn ready(env: &Env) -> bool {
    crate::store::rows(
        env,
        &Statement {
            sql: "SELECT 1 FROM migrations WHERE id = ?".into(),
            params: vec![json!(rule::MIGRATION)],
        },
    )
    .await
    .is_ok_and(|rows| !rows.is_empty())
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
    let rows = crate::store::rows(env, &rule::projected_parts(run, seq)).await?;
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
    crate::store::batch(
        env,
        rule::project_part(run, u64::from(part), lines, invalid),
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
    let seq = object_json::<Checkpoint>(&bucket, manifest::checkpoint_key(&args.run))
        .await?
        .map(|c| c.seq);
    let mut part = args.part;
    let mut done = 0;
    while done < rule::PROJECT_PARTS && seq.is_none_or(|n| part < n) {
        let key = manifest::part_key(&args.run, part);
        let Some(object) = bucket.get(&key).execute().await? else {
            break;
        };
        if object.size() > pigeon_ingest::managed_destination::MAX_CONTROL {
            return json_answer(
                413,
                json!({"error": "A manifest part exceeds the rebuild limit."}),
            );
        }
        let Some(body) = object.body() else {
            break;
        };
        let (lines, invalid) = crate::parse_lines(&body.text().await?);
        crate::store::batch(env, rule::project_part(&args.run, part, &lines, invalid)).await?;
        part += 1;
        done += 1;
    }
    let more = seq.is_some_and(|n| part < n);
    console_log!("archive evidence: {done} parts projected");
    json_answer(
        200,
        json!({
            "run": args.run, "projected_parts": done, "checkpoint_parts": seq,
            "next_part": more.then_some(part),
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
    if !ready(env).await || !crate::index_ready(env).await {
        return json_answer(
            409,
            json!({"error": "The archive deletion migration is not applied; approve the instance's current Data Worker plan."}),
        );
    }
    let store = Bound { env };
    match request.op {
        Op::Review => {
            let Ok(args) = serde_json::from_value::<rule::Review>(request.arguments) else {
                return json_answer(400, json!({"error": "Invalid review arguments."}));
            };
            if !args.valid() {
                return json_answer(400, json!({"error": "Invalid review arguments."}));
            }
            let facts = run_facts(env, &args.run).await?;
            match rule::review(&store, &facts, &args).await {
                Ok(answer) => {
                    console_log!(
                        "archive review: {} eligible, {} refused",
                        answer["eligible"].as_array().map_or(0, Vec::len),
                        answer["refused"].as_array().map_or(0, Vec::len)
                    );
                    json_answer(200, answer)
                }
                Err(_) => json_answer(503, json!({"error": "The index could not be read."})),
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
            let facts = run_facts(env, &args.run).await?;
            match rule::apply(&store, &facts, &args, now_ms()).await {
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
