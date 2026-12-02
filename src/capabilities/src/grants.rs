//! Time-bound approval delegation (docs/plans/approval-delegation.md): an agent proposes a grant
//! (`approvals_grant_propose`); the person approves it with their passkey on the console, as any
//! approval, which is the only way a grant is made; the agent then approves, without the person,
//! ingest plans that match it exactly (`approvals_approve_delegated`), each taking one use. The
//! person revokes it any time. The model and the matcher are [`pigeon_core::approval_grant`]'s;
//! the Directory keeps grants and takes uses atomically.

use pigeon_core::approval::{self, Kind as ApprovalKind, Record};
use pigeon_core::approval_grant::{self as ag, Grant, IngestConstraints, Spec};
use pigeon_core::mcp::Tool;
use pigeon_core::policy::{Answer, Decision, Kind};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::users::{Caller, User, directory};
use crate::{Context, arg};

/// The tool an agent proposes a grant with.
pub const PROPOSE_TOOL: &str = "approvals_grant_propose";
/// The tool an agent approves a plan with, under a grant.
pub const APPROVE_TOOL: &str = "approvals_approve_delegated";
/// Who writes this module's audit lines.
const BY: &str = "delegation";
/// The rule audit lines name.
const RULE: &str = "approval-delegation";

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

fn now() -> i64 {
    worker::js_sys::Date::now() as i64
}

/// `approvals_grant_propose`, for the approvals capability to list.
pub fn propose_tool() -> Tool {
    Tool {
        name: PROPOSE_TOOL,
        description: "Ask the person to let you approve, without them, a few DigitalOcean \
                          `data_ingest_plan` runs of one exact shape: one instance, one \
                          connection, an exact key list, dry_run, keep_archives and \
                          reopen_kept_archives as given, at most max_live_bytes written, a cost \
                          bound of at most max_usd, until expires_in_minutes (at most 1440) and \
                          at most `uses` (1 to 3) approvals. Answers an approval id; nothing is \
                          granted until the person approves it with their passkey on the \
                          console. Only data_ingest_plan can be delegated.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "tool": { "type": "string", "enum": ag::ALLOWED_TOOLS },
                "instance": { "type": "string" },
                "connection": { "type": "string", "description": "Name of the approved bucket connection the plans read." },
                "keys": { "type": "array", "items": { "type": "string" }, "description": "The exact keys the plans read; a plan must list exactly this set." },
                "dry_run": { "type": "boolean" },
                "keep_archives": { "type": "boolean" },
                "reopen_kept_archives": { "anyOf": [{ "type": "boolean" }, { "type": "string", "enum": ["all"] }] },
                "max_live_bytes": { "type": "integer", "minimum": 1 },
                "max_usd": { "type": "number", "exclusiveMinimum": 0 },
                "max_minutes": { "type": "integer", "minimum": 1, "maximum": 1440 },
                "allow_continuation": { "type": "boolean", "description": "Whether a continuation of an earlier run is covered. Default false." },
                "archive_inflated_gib": { "type": "integer", "minimum": 1, "description": "The plan's ZIP inflation limit per archive tree, when not the default; must be equal." },
                "archive_member_gib": { "type": "integer", "minimum": 1, "description": "The plan's limit per extracted member, when not the default; must be equal." },
                "skip_over": { "type": "integer", "minimum": 1, "description": "The plan's skip_over in bytes, when set; must be equal." },
                "scratch_gib": { "type": "integer", "minimum": 1, "description": "The plan's scratch in GiB, when stated; must be equal." },
                "expires_in_minutes": { "type": "integer", "minimum": 1, "maximum": 1440 },
                "uses": { "type": "integer", "minimum": 1, "maximum": ag::MAX_USES, "description": "Default 1." }
            },
            "required": ["tool", "instance", "connection", "keys", "dry_run", "keep_archives", "max_live_bytes", "max_usd", "expires_in_minutes"]
        }),
    }
}

/// `approvals_approve_delegated`, for the approvals capability to list.
pub fn approve_tool() -> Tool {
    Tool {
        name: APPROVE_TOOL,
        description: "Approve your own pending ingest plan approval `id` under grant `grant`, \
                          which the person approved with their passkey: only when the plan \
                          matches the grant exactly, and once per use. Answers whether it was \
                          approved, the uses left, and whether the platform now runs it.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "The pending ingest plan approval." },
                "grant": { "type": "string", "description": "The grant's id: its approval's." }
            },
            "required": ["id", "grant"]
        }),
    }
}

/// The caller of a grant tool: an agent acting for a person.
fn agent<'a>(cx: &Context<'a>) -> Result<(&'a Caller, &'a User)> {
    let caller = cx.caller.ok_or_else(|| bad("no caller"))?;
    if caller.user.kind == "standard" {
        return Err(bad(
            "delegation is for an agent acting for a person; a person approves on the console",
        ));
    }
    let person = caller
        .acting_for
        .as_ref()
        .filter(|u| u.kind == "standard")
        .ok_or_else(|| bad("delegation needs an agent linked to a person"))?;
    Ok((caller, person))
}

/// `reopen_kept_archives` as an argument gives it: false or absent is off.
fn reopen_arg(v: &Value) -> std::result::Result<Option<String>, String> {
    match v {
        Value::Null | Value::Bool(false) => Ok(None),
        Value::Bool(true) => Ok(Some("true".into())),
        Value::String(s) if s == "all" => Ok(Some("all".into())),
        _ => Err("reopen_kept_archives must be true, false, or \"all\"".into()),
    }
}

/// The grant `args` ask for, for `grantee_id`, at `now_ms`, checked. Pure.
pub fn spec_of(args: &Value, grantee_id: &str, now_ms: i64) -> std::result::Result<Spec, String> {
    let text = |k: &str| {
        args[k]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("`{k}` is required"))
    };
    let flag = |k: &str| {
        args[k]
            .as_bool()
            .ok_or_else(|| format!("`{k}` must be true or false"))
    };
    let keys: Vec<String> = args["keys"]
        .as_array()
        .ok_or("`keys` must be a list of the exact keys")?
        .iter()
        .map(|k| {
            k.as_str()
                .map(str::to_string)
                .ok_or("each key must be text")
        })
        .collect::<std::result::Result<_, _>>()?;
    let minutes = args["expires_in_minutes"]
        .as_i64()
        .filter(|m| (1..=24 * 60).contains(m))
        .ok_or("`expires_in_minutes` must be 1 to 1440")?;
    let uses = match &args["uses"] {
        Value::Null => 1,
        v => v
            .as_u64()
            .filter(|n| (1..=u64::from(ag::MAX_USES)).contains(n))
            .ok_or(format!("`uses` must be 1 to {}", ag::MAX_USES))? as u8,
    };
    let max_minutes = match &args["max_minutes"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .and_then(|m| u16::try_from(m).ok())
                .ok_or("`max_minutes` must be 1 to 1440")?,
        ),
    };
    let opt_u64 = |k: &str| match &args[k] {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .map(Some)
            .ok_or(format!("`{k}` must be a whole number")),
    };
    let opt_u32 = |k: &str| {
        opt_u64(k)?
            .map(|n| u32::try_from(n).map_err(|_| format!("`{k}` is too large")))
            .transpose()
    };
    let allow_continuation = match &args["allow_continuation"] {
        Value::Null => false,
        _ => flag("allow_continuation")?,
    };
    let spec = Spec {
        tool: text("tool")?,
        instance: text("instance")?,
        grantee_id: grantee_id.to_string(),
        constraints: IngestConstraints {
            connection: text("connection")?,
            keys: ag::normalize_keys(&keys),
            dry_run: flag("dry_run")?,
            keep_archives: flag("keep_archives")?,
            reopen_kept_archives: reopen_arg(&args["reopen_kept_archives"])?,
            max_live_bytes: args["max_live_bytes"]
                .as_u64()
                .ok_or("`max_live_bytes` must be a whole number of bytes")?,
            max_usd: args["max_usd"]
                .as_f64()
                .ok_or("`max_usd` must be a number")?,
            max_minutes,
            allow_continuation,
            archive_inflated_gib: opt_u32("archive_inflated_gib")?,
            archive_member_gib: opt_u32("archive_member_gib")?,
            skip_over: opt_u64("skip_over")?,
            scratch_gib: opt_u32("scratch_gib")?,
        },
        expires_ms: now_ms.saturating_add(minutes * 60_000),
        uses,
    };
    ag::validate_spec(&spec, now_ms)?;
    Ok(spec)
}

/// What the person sees of grant `spec` for `grantee`: every limit, and the keys' count and
/// digest (the keys themselves under `objects`, since a summary hides fields named for keys).
pub fn summary_of(spec: &Spec, grantee: &str, acting_for: &str) -> Value {
    json!({
        "instance": spec.instance,
        "tool": spec.tool,
        "grantee": grantee,
        "acting_for": acting_for,
        "lines": ag::lines(spec),
        "objects": spec.constraints.keys,
        "objects_sha256": ag::keys_digest(&spec.constraints.keys),
        "uses": spec.uses,
        "until_ms": spec.expires_ms,
    })
}

/// `approvals_grant_propose`: asks the person for a grant; answers the approval's id.
pub async fn propose(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let (caller, person) = agent(cx)?;
    let t = now();
    let spec = spec_of(args, &caller.user.id, t).map_err(bad)?;
    if crate::instances::one(cx.env, &spec.instance)
        .await?
        .is_none()
    {
        return Err(bad(format!("no instance `{}`", spec.instance)));
    }
    let payload = serde_json::to_value(&spec)?;
    let kind = ApprovalKind::Other(ag::KIND.into());
    let digest = approval::payload_digest(&kind, &spec.instance, &payload);
    let made = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": ag::KIND,
            "subject": spec.instance,
            "digest": digest,
            "summary": summary_of(&spec, &caller.user.name, &person.name),
            "payload": payload,
            "caller_id": caller.user.id,
            "approver_id": person.id,
        }),
    )
    .await?;
    let r: Record = serde_json::from_value(made["record"].clone())?;
    if made["existing"] != true {
        audit(
            cx.env,
            &caller.user.name,
            &spec.tool,
            Decision::Deny,
            format!(
                "grant {} proposed for {}: waits for the person's passkey",
                r.id, spec.instance
            ),
            caller.run.as_deref(),
        )
        .await?;
        if crate::apple::push::NOTIFY_APPROVALS {
            let body = format!(
                "{} asks to approve up to {} ingest run(s) on {} for you.",
                caller.user.name, spec.uses, spec.instance
            );
            let sent = crate::apple::push::notify(
                cx.env,
                &person.id,
                "Delegation waiting",
                &body,
                "pigeon://approvals",
                &format!("approval:{}", r.id),
            )
            .await;
            if let Err(e) = sent {
                worker::console_log!("grants: push for approval {} failed: {e}", r.id);
            }
        }
    }
    Ok(json!({
        "approval": r.id,
        "waits_until_ms": r.expires_ms,
        "lines": ag::lines(&spec),
        "note": format!(
            "Nothing is granted yet: grant `{id}` waits for the person's passkey on the console. \
             Once approved, call `{APPROVE_TOOL}` with a matching plan's approval id and \
             \"grant\": \"{id}\". `approvals_status` says where it stands.",
            id = r.id
        ),
    }))
}

/// Why agent `caller_id` may not approve `target` under grant `g` at `now_ms`, given the
/// planned run's facts `facts` (read from `target`'s payload): the grant must be usable, the
/// target an ingest plan asked for by the grant's agent, for the grant's person, whose payload
/// is the one its digest names, and that matches the grant exactly. Pure.
pub fn delegation_refusal(
    target: &Record,
    g: &Grant,
    caller_id: &str,
    now_ms: i64,
    facts: impl FnOnce(&Value) -> std::result::Result<ag::IngestFacts, String>,
) -> std::result::Result<(), String> {
    ag::usable(g, caller_id, now_ms)?;
    if ag::never(&g.spec.tool) || !ag::ALLOWED_TOOLS.contains(&g.spec.tool.as_str()) {
        return Err(format!(
            "grant {} is for a tool that is never delegated",
            g.id
        ));
    }
    if ag::never_kind(target.kind.name()) {
        return Err(format!(
            "approval {} is of a kind that is never delegated; it waits for the person's passkey",
            target.id
        ));
    }
    if target.kind.name() != ag::TARGET_KIND {
        return Err(format!(
            "approval {} is not an ingest plan; only those may be approved under a grant",
            target.id
        ));
    }
    if target.approver_id.as_deref() != Some(g.person_id.as_str()) {
        return Err(format!(
            "approval {} is not for the person who granted {}",
            target.id, g.id
        ));
    }
    if target.caller_id != g.grantee_id {
        return Err(format!(
            "approval {} was asked for by another caller",
            target.id
        ));
    }
    if approval::payload_digest(&target.kind, &target.subject, &target.payload) != target.digest {
        return Err(format!(
            "approval {}'s plan is not the one it was asked for",
            target.id
        ));
    }
    let f = facts(&target.payload)?;
    ag::matches(&g.spec.constraints, &g.spec.instance, &f).map_err(|why| {
        format!(
            "approval {} does not match grant {}: {why}",
            target.id, g.id
        )
    })
}

/// `approvals_approve_delegated`: approves the caller's pending ingest plan `id` under grant
/// `grant`, then hands it to the runner as a person's approval would be.
pub async fn approve(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let (caller, _) = agent(cx)?;
    let id = arg(args, "id")?;
    let grant = arg(args, "grant")?;
    let done = directory(
        cx.env,
        "approval.delegate",
        json!({ "id": id, "grant": grant, "caller_id": caller.user.id }),
    )
    .await?;
    if let Some(why) = done["refused"].as_str() {
        audit(
            cx.env,
            &caller.user.name,
            "data_ingest_plan",
            Decision::Deny,
            format!("approval {id} not approved under grant {grant}: {why}"),
            caller.run.as_deref(),
        )
        .await?;
        return Err(bad(format!("not approved: {why}")));
    }
    let r: Record = serde_json::from_value(done["record"].clone())?;
    let g: Grant = serde_json::from_value(done["grant"].clone())?;
    audit(
        cx.env,
        &caller.user.name,
        &g.spec.tool,
        Decision::Allow,
        format!(
            "approval {} approved by {} under grant {}, not by the person; {} use(s) left",
            r.id, caller.user.name, g.id, g.uses_left
        ),
        caller.run.as_deref(),
    )
    .await?;
    let runs = matches!(crate::approvals::follow_up(&r), Ok(Some(_)));
    let queued = if runs && approval::runnable(&r, now()).is_ok() {
        match crate::approver::enqueue(cx.env, &r.id).await {
            Ok(()) => true,
            Err(e) => {
                worker::console_error!("approval {} not handed to the runner: {e}", r.id);
                false
            }
        }
    } else {
        false
    };
    Ok(json!({
        "approved": true,
        "id": r.id,
        "grant": g.id,
        "uses_left": g.uses_left,
        "runs_on_approval": queued,
        "note": if queued {
            "Approved under the grant: the platform runs it now, once, as you. \
             `approvals_status` answers its result."
        } else {
            "Approved under the grant: call data_ingest_start with it as `plan` within 10 minutes."
        },
    }))
}

/// `person` revokes grant `id`, which must be theirs: no further use is taken. The console's
/// write.
pub async fn revoke(env: &Env, id: &str, person: &User) -> Result<Value> {
    let done = directory(
        env,
        "grant.revoke",
        json!({ "id": id, "person_id": person.id }),
    )
    .await?;
    if let Some(why) = done["refused"].as_str() {
        return Err(bad(why));
    }
    let g: Grant = serde_json::from_value(done["grant"].clone())?;
    audit(
        env,
        &person.name,
        &g.spec.tool,
        Decision::Deny,
        format!("grant {} revoked by {}", g.id, person.name),
        None,
    )
    .await?;
    Ok(json!({ "message": format!(
        "Revoked: {} can no longer approve anything for you on {} under this grant.",
        if g.grantee_name.is_empty() { "the agent" } else { g.grantee_name.as_str() },
        g.spec.instance
    ) }))
}

/// One grant as the approvals list and console show it. Pure.
pub fn delegation_item(g: &Grant) -> Value {
    json!({
        "id": g.id,
        "instance": g.spec.instance,
        "tool": g.spec.tool,
        "grantee": g.grantee_name,
        "grantee_id": g.grantee_id,
        "uses": g.spec.uses,
        "uses_left": g.uses_left,
        "expires_ms": g.spec.expires_ms,
        "revoked_ms": g.revoked_ms,
        "created_ms": g.created_ms,
        "used": g.used,
        "lines": ag::lines(&g.spec),
        "objects_sha256": ag::keys_digest(&g.spec.constraints.keys),
    })
}

/// Whether grant `g` can still be used at `now_ms`. Pure.
pub fn active(g: &Grant, now_ms: i64) -> bool {
    g.revoked_ms.is_none() && g.uses_left > 0 && now_ms < g.spec.expires_ms
}

/// The grants `person` made that are still active, as [`delegation_item`]s, soonest to end
/// first.
pub async fn active_for(env: &Env, person: &User) -> Result<Vec<Value>> {
    let got = directory(env, "grant.list", json!({ "person_id": person.id })).await?;
    let all: Vec<Grant> = serde_json::from_value(got["grants"].clone()).unwrap_or_default();
    let t = now();
    let mut live: Vec<&Grant> = all.iter().filter(|g| active(g, t)).collect();
    live.sort_by_key(|g| g.spec.expires_ms);
    Ok(live.into_iter().map(delegation_item).collect())
}

/// One audit line about `tool`, by `actor`.
async fn audit(
    env: &Env,
    actor: &str,
    tool: &str,
    decision: Decision,
    reason: String,
    run: Option<&str>,
) -> Result<()> {
    let req = crate::policy::request(actor, Kind::CallTool, tool);
    let a = Answer {
        decision,
        rule: Some(RULE.into()),
        reason,
        needs: None,
    };
    crate::policy::record(env, BY, &req, &a, run).await
}
