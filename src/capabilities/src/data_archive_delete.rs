//! Deleting archive blobs a run proved redundant, with the instance owner's passkey
//! (docs/plans/data-delete-archives.md). `data_archive_delete_plan` reviews a finished run on the
//! instance's Data Worker (read-only) and asks the owner to approve the exact eligible blobs and
//! their evidence digests; once approved, `data_archive_delete_apply` re-reviews them, spends the
//! approval and has the Data Worker delete them. The rule is `pigeon_ingest::archive_delete`'s.

use pigeon_core::approval::{self, Kind as ApprovalKind, Record, State};
use pigeon_core::mcp::Tool;
use pigeon_core::policy::{Answer, Decision, Kind as PolicyKind};
use pigeon_ingest::archive_delete::{self as rule, APPLY_TOOL, Item, KIND, Op, PLAN_TOOL};
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::Context;
use crate::instances::record::Instance;
use crate::instances::tools::Registration;
use crate::membership::{self, Role};
use crate::users::{User, directory, person_of};

/// How long a plan waits for the owner: a day.
const PENDING_MS: i64 = 24 * 3_600_000;

/// The instance tools, for the data-ingest capability's registrations.
pub const REGISTRATIONS: [Registration; 2] = [
    Registration {
        name: PLAN_TOOL,
        description: Some(
            "Review a finished run's archive blobs it extracted completely, and ask the owner to approve deleting the eligible ones.",
        ),
        arguments: &[
            "run",
            "sha256s",
            "cursor",
            "limit",
            "rebuild_evidence",
            "part",
        ],
    },
    Registration {
        name: APPLY_TOOL,
        description: Some("Delete the archive blobs of an approved deletion plan."),
        arguments: &["plan"],
    },
];

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

pub fn tools() -> Vec<Tool> {
    let instance =
        json!({ "type": "string", "description": "The instance, such as `willowgraysen`." });
    vec![
        Tool {
            name: PLAN_TOOL,
            description: "Review the archive blobs (whole zips) a finished, succeeded ingest run \
                with keep_archives false extracted completely, each with its evidence or the \
                reason it is refused, a page at a time; then ask the instance owner to approve \
                deleting exactly the eligible ones. Nothing is deleted until \
                data_archive_delete_apply runs on the approval. With rebuild_evidence, rebuild the \
                run's evidence from its manifest a few parts at a time instead.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "instance": instance,
                    "run": { "type": "string", "description": "The run that extracted the archives." },
                    "sha256s": { "type": "array", "items": { "type": "string" }, "minItems": 1,
                        "maxItems": rule::MAX_ITEMS, "description": "Only these blobs." },
                    "cursor": { "type": "string", "description": "The previous page's next_cursor." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": rule::MAX_ITEMS },
                    "rebuild_evidence": { "type": "boolean", "description": "Rebuild the completed run's evidence projection in two passes; answers next_part as the resume cursor." },
                    "part": { "type": "integer", "minimum": 0, "description": "With rebuild_evidence: the part to start from." },
                },
                "required": ["instance", "run"],
            }),
        },
        Tool {
            name: APPLY_TOOL,
            description: "Delete the archive blobs of an approved data_archive_delete_plan: each \
                is reviewed again and must carry the evidence digest approved. Calling again \
                resumes a deletion that stopped and answers blobs already deleted as such.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "instance": instance,
                    "plan": { "type": "string", "description": "The plan's approval id." },
                },
                "required": ["plan"],
            }),
        },
    ]
}

/// What the owner reads on the Approvals tab: counts, sizes and short hashes, never a name.
pub fn summary_lines(instance: &str, run: &str, items: &[Item], evidence: &[Value]) -> Vec<String> {
    let bytes: u64 = items.iter().map(|i| i.size).sum();
    let gb = |b: u64| format!("{:.1} GB", b as f64 / 1e9);
    let mut lines = vec![
        format!(
            "Delete {} archive blob{} ({}) from {instance}'s Data bucket and its index.",
            items.len(),
            if items.len() == 1 { "" } else { "s" },
            gb(bytes)
        ),
        format!(
            "Run {run} extracted each completely with keep_archives false: every member stored \
             or already held, no other sighting keeps them. Its source copy and the B2 backup \
             are not touched."
        ),
    ];
    for item in items {
        let members = evidence
            .iter()
            .find(|e| e["sha256"] == item.sha256.as_str())
            .and_then(|e| e["evidence"]["members"].as_u64())
            .unwrap_or(0);
        lines.push(format!(
            "{}… {}, {members} members",
            &item.sha256[..12],
            gb(item.size)
        ));
    }
    lines
}

/// The approval's digest of `payload` for `instance`.
pub fn digest(instance: &str, payload: &Value) -> String {
    approval::payload_digest(&ApprovalKind::Other(KIND.into()), instance, payload)
}

/// The person a call is made for, who must be the instance's explicit owner.
async fn owner<'a>(cx: &'a Context<'a>, instance: &str) -> Result<&'a User> {
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("An authorized person is required."))?;
    if membership::access(cx.env, &person.id)
        .await?
        .roles
        .get(membership::key(instance))
        != Some(&Role::Owner)
    {
        return Err(bad(
            "Deleting archive blobs requires an explicit instance owner.",
        ));
    }
    Ok(person)
}

fn standalone(record: &Instance) -> bool {
    crate::data_store::enabled(record) && !crate::data_store::inline(record)
}

/// Sends `op` with `arguments` to the instance's Data Worker, signed with its key.
async fn call(cx: &Context<'_>, instance: &str, op: Op, arguments: Value) -> Result<Value> {
    let record = crate::instances::one(cx.env, instance)
        .await?
        .filter(standalone)
        .ok_or_else(|| bad("Archive deletion requires an approved standalone Data Worker."))?;
    let body = serde_json::to_value(rule::Request {
        instance: instance.to_string(),
        op,
        arguments,
    })?;
    if body.to_string().len() > rule::MAX_REQUEST {
        return Err(bad("The request exceeds its size limit."));
    }
    let (url, key) = crate::data_store::reach(cx.env, &record).await?;
    let answer = crate::ingest::net::data_post(
        &url,
        rule::PATH,
        &key,
        worker::Date::now().as_millis() as i64,
        &body,
    )
    .await?;
    if answer.len() > rule::MAX_RESPONSE {
        return Err(bad("The Data Worker's answer exceeds its size limit."));
    }
    serde_json::from_str(&answer).map_err(|_| {
        bad("The Data Worker did not answer an archive review. Apply the current instance plan.")
    })
}

fn instance_of<'a>(cx: &Context<'_>, args: &'a Value) -> Result<&'a str> {
    let instance = args["instance"]
        .as_str()
        .ok_or_else(|| bad("Choose an instance."))?;
    if cx.instance.is_some_and(|s| s.instance() != instance) {
        return Err(bad("The request belongs to another instance."));
    }
    Ok(instance)
}

/// `data_archive_delete_plan`.
pub async fn plan(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let instance = instance_of(cx, args)?;
    let known = [
        "instance",
        "run",
        "sha256s",
        "cursor",
        "limit",
        "rebuild_evidence",
        "part",
    ];
    if args
        .as_object()
        .is_none_or(|o| o.keys().any(|k| !known.contains(&k.as_str())))
    {
        return Err(bad("The request has an unknown argument."));
    }
    let run = crate::arg(args, "run")?.to_string();
    let person = owner(cx, instance).await?;
    if args["rebuild_evidence"] == true {
        let part = args["part"].as_u64().unwrap_or(0);
        let mut answer = call(
            cx,
            instance,
            Op::Project,
            serde_json::to_value(rule::Project { run, part })?,
        )
        .await?;
        answer["note"] = json!(
            "Pass next_part back as part until it is null, then review. If paused, resume from \
             next_part after addressing the reason."
        );
        return Ok(answer);
    }
    let review = rule::Review {
        run: run.clone(),
        sha256s: match &args["sha256s"] {
            Value::Null => None,
            list => Some(
                serde_json::from_value(list.clone())
                    .map_err(|_| bad("sha256s must be a list of SHA-256 digests."))?,
            ),
        },
        cursor: args["cursor"].as_str().map(str::to_string),
        limit: args["limit"].as_u64().map(|n| n as usize),
    };
    if !review.valid() {
        return Err(bad(
            "Give a run id, and at most 25 lowercase SHA-256 digests or a cursor and limit 1 to 25.",
        ));
    }
    let mut answer = call(cx, instance, Op::Review, serde_json::to_value(&review)?).await?;
    let eligible = answer["eligible"].as_array().cloned().unwrap_or_default();
    let mut items: Vec<Item> = eligible
        .iter()
        .filter_map(|e| {
            Some(Item {
                sha256: e["sha256"].as_str()?.to_string(),
                size: e["size"].as_u64()?,
                evidence_digest: e["evidence_digest"].as_str()?.to_string(),
            })
        })
        .collect();
    items.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    if items.is_empty() || !rule::valid_items(&items) {
        answer["applies"] = json!(false);
        answer["note"] = json!("Nothing on this page is eligible; nothing was asked.");
        return Ok(answer);
    }
    let caller = cx
        .caller
        .ok_or_else(|| bad("Planning needs a known caller."))?;
    let payload = rule::approval_payload(instance, &run, &items);
    let lines = summary_lines(instance, &run, &items, &eligible);
    let made = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": KIND,
            "subject": instance,
            "digest": digest(instance, &payload),
            "summary": { "plan": lines },
            "payload": payload,
            "caller_id": caller.user.id,
            "approver_id": person.id,
            "pending_ms": PENDING_MS,
        }),
    )
    .await?;
    answer["applies"] = json!(true);
    answer["plan"] = json!(lines);
    answer["approval"] = made["record"]["id"].clone();
    answer["waits_until_ms"] = made["record"]["expires_ms"].clone();
    answer["note"] = json!(
        "Nothing is deleted until the instance owner approves this plan with their passkey on \
         the console's Approvals tab; then the platform runs data_archive_delete_apply once, as \
         you. approvals_status {id: <this approval>} says how it went."
    );
    Ok(answer)
}

/// One policy audit line for a deletion run: counts only.
async fn audit(
    cx: &Context<'_>,
    actor: &str,
    id: &str,
    instance: &str,
    answer: &Value,
) -> Result<()> {
    let count = |state: &str| {
        answer["outcomes"]
            .as_array()
            .map_or(0, |o| o.iter().filter(|x| x["outcome"] == state).count())
    };
    let req = crate::policy::request(actor, PolicyKind::CallTool, APPLY_TOOL);
    let a = Answer {
        decision: Decision::Allow,
        rule: None,
        reason: format!(
            "approval {id} on {instance}: {} archive blobs deleted ({} bytes), {} already deleted, {} refused",
            count("deleted"),
            answer["deleted_bytes"].as_u64().unwrap_or(0),
            count("already_deleted"),
            count("refused"),
        ),
        needs: None,
    };
    crate::policy::record(cx.env, "data_archive_delete", &req, &a, None).await
}

/// `data_archive_delete_apply`: the approved plan's blobs, reviewed again with their approved
/// evidence digests, deleted by the Data Worker. A plan already used (a run that stopped part
/// way) resumes: the Data Worker finishes the deletions it started and re-reviews the rest.
pub async fn apply(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("Applying needs a known caller."))?;
    let id = crate::arg(args, "plan")?;
    let got = directory(cx.env, "approval.get", json!({ "id": id })).await?;
    let record: Record = serde_json::from_value(got)
        .map_err(|_| bad(format!("There is no archive deletion approval {id}.")))?;
    if record.kind != ApprovalKind::Other(KIND.into()) {
        return Err(bad(format!("There is no archive deletion approval {id}.")));
    }
    let (instance, run, items) = rule::payload_items(&record.payload)
        .ok_or_else(|| bad("The approval does not hold a deletion plan."))?;
    if record.subject != instance
        || args["instance"].as_str().is_some_and(|i| i != instance)
        || cx.instance.is_some_and(|s| s.instance() != instance)
    {
        return Err(bad("The approval belongs to another instance."));
    }
    let person = owner(cx, &instance).await?;
    if record.digest != digest(&instance, &record.payload) {
        return Err(bad(
            "The approval's plan is not the one approved; nothing runs.",
        ));
    }
    match record.state {
        State::Approved => {
            // The blobs must still be eligible with the evidence approved, before the approval
            // is spent; the Data Worker checks each again as it deletes it.
            let review = rule::Review {
                run: run.clone(),
                sha256s: Some(items.iter().map(|i| i.sha256.clone()).collect()),
                cursor: None,
                limit: None,
            };
            let now = call(cx, &instance, Op::Review, serde_json::to_value(&review)?).await?;
            if let Some(r) = now.get("run_refused").filter(|r| !r.is_null()) {
                return Err(bad(format!(
                    "The run no longer proves these archives redundant: {}. Nothing was deleted.",
                    r["detail"].as_str().unwrap_or("refused")
                )));
            }
            let current: Vec<(String, String)> = now["eligible"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    Some((
                        e["sha256"].as_str()?.to_string(),
                        e["evidence_digest"].as_str()?.to_string(),
                    ))
                })
                .collect();
            if items
                .iter()
                .any(|i| !current.contains(&(i.sha256.clone(), i.evidence_digest.clone())))
            {
                return Err(bad(
                    "The evidence changed since the plan was approved (or a blob is no longer \
                     eligible); nothing was deleted. Plan again.",
                ));
            }
            let taken = directory(
                cx.env,
                "approval.take",
                json!({ "id": id, "digest": record.digest, "caller_id": caller.user.id }),
            )
            .await?;
            if let Some(why) = taken["refused"].as_str() {
                return Err(bad(format!("The plan does not run: {why}.")));
            }
        }
        // Spent by a run that stopped: the Data Worker resumes it from its journal, and only
        // the caller it was approved for may.
        State::Used if record.caller_id == caller.user.id => {}
        State::Pending => {
            return Err(bad(format!(
                "Approval {id} waits for the owner's passkey on the console's Approvals tab."
            )));
        }
        _ => {
            return Err(bad(format!(
                "Approval {id} cannot run: it is {}.",
                record.state.name()
            )));
        }
    }
    let answer = call(
        cx,
        &instance,
        Op::Apply,
        serde_json::to_value(rule::Apply {
            approval: id.to_string(),
            run,
            items,
        })?,
    )
    .await?;
    audit(cx, &person.name, id, &instance, &answer).await?;
    Ok(answer)
}
