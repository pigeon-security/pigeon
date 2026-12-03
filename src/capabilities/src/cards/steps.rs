//! The steps of an approval card that read or write the Directory, or make writes: the
//! console's `/console/card/*` routes, the `card-approve` write, `app_cards`, the timeline's
//! pinned cards and the `card_propose` tool. The rules they follow are the parent module's.

use pigeon_core::approval::Record;
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use super::*;
use crate::Context;
use crate::console::write::{self as console_write, Step};
use crate::membership::{self, Access, Role};
use crate::users::{User, directory};

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

fn now() -> i64 {
    worker::js_sys::Date::now() as i64
}

/// A state's name, as reads answer it.
fn named(s: State) -> String {
    crate::to_value(s).as_str().unwrap_or("closed").to_string()
}

/// Card `id` with its payload; refused when there is none.
async fn load(env: &Env, id: &str) -> Result<(Record, Payload)> {
    let got = directory(env, "approval.get", json!({ "id": id })).await?;
    serde_json::from_value::<Option<Record>>(got)?
        .and_then(|r| payload_of(&r).map(|p| (r, p)))
        .ok_or_else(|| bad(format!("There is no card {id}.")))
}

/// The records the Directory still has of the cards `ids` names, leaving out those in `have`.
async fn records(env: &Env, ids: &[String], have: &[Record]) -> Result<Vec<Record>> {
    let mut out: Vec<Record> = Vec::new();
    for id in ids {
        if have.iter().chain(&out).any(|r| &r.id == id) {
            continue;
        }
        let got = directory(env, "approval.get", json!({ "id": id })).await?;
        if let Some(r) = serde_json::from_value::<Option<Record>>(got)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Card `r`'s view for a reader with `access`, read now. A reader always sees the card they
/// just acted on, however long ago it ended.
async fn view_now(env: &Env, r: &Record, access: &Access) -> Result<View> {
    let p = payload_of(r).ok_or_else(|| bad(format!("{} is not a card.", r.id)))?;
    let known = records(env, &p.waits, &[]).await?;
    view_of(r, &known, access, now())
        .ok_or_else(|| bad(format!("You are not a member of {}.", p.space)))
}

/// Card `r`'s state, read now; `None` when it is not a card (`approvals_status`).
pub async fn state_now(env: &Env, r: &Record) -> Result<Option<State>> {
    let Some(p) = payload_of(r) else {
        return Ok(None);
    };
    let known = records(env, &p.waits, &[]).await?;
    let t = now();
    let done = |id: &str| {
        known.iter().any(|w| {
            w.id == id
                && payload_of(w).is_some_and(|wp| state(w, &wp, &|_| false, t) == State::Done)
        })
    };
    Ok(Some(state(r, &p, &done, t)))
}

/// Refuses `person` unless they have `need` on `space`; answers their access.
async fn require(env: &Env, person: &User, space: &str, need: Role) -> Result<Access> {
    let access = membership::access(env, &person.id).await?;
    match access.role(space) {
        Some(have) if have >= need => Ok(access),
        have => Err(bad(membership::refusal(space, need, have))),
    }
}

/// `p`'s space resolved for `access` (an unknown one is the home instance's, as a write's
/// is), checked to be what every write is about.
fn located(access: &Access, p: &mut Payload) -> Result<()> {
    p.space = access
        .concerned(Some(&p.space))
        .ok_or_else(|| bad("There is no home instance yet, so only an admin can propose."))?;
    let problems = space_problems(access, &p.space, &p.writes);
    if !problems.is_empty() {
        return Err(bad(problems.join(" ")));
    }
    Ok(())
}

/// [`located`], with operator or above on the space.
fn placed(access: &Access, p: &mut Payload) -> Result<()> {
    located(access, p)?;
    access.check(Some(&p.space), Role::Operator).map_err(bad)
}

/// Makes a new card of `p`, asked by caller `caller_id`, or answers the one already open for
/// the same space, actions and targets: `(record, existing)`.
async fn create(env: &Env, caller_id: &str, p: &Payload) -> Result<(Record, bool)> {
    let made = directory(
        env,
        "approval.create",
        json!({
            "kind": KIND,
            "subject": p.space,
            "digest": digest(p),
            "summary": { "instance": p.space, "title": p.title, "request": key(&p.space, &p.writes) },
            "payload": p,
            "caller_id": caller_id,
            "approver_id": Value::Null,
        }),
    )
    .await?;
    let r: Record = serde_json::from_value(made["record"].clone())?;
    Ok((r, made["existing"] == true))
}

/// Replaces card `r`'s payload with `p`, unless the card changed since it was read.
async fn put(env: &Env, r: &Record, p: &Payload) -> Result<Record> {
    let done = directory(
        env,
        "approval.card_update",
        json!({ "id": r.id, "was": r.digest, "payload": p, "digest": digest(p) }),
    )
    .await?;
    if let Some(why) = done["refused"].as_str() {
        return Err(bad(why.to_string()));
    }
    Ok(serde_json::from_value(done["record"].clone())?)
}

/// Refuses a change to card `r` unless it is still open and not approved.
fn still_open(r: &Record, p: &Payload) -> Result<()> {
    match state(r, p, &|_| true, now()) {
        State::Draft | State::Failed | State::Waiting | State::Ready => Ok(()),
        s => Err(bad(format!(
            "This card is {}, so it no longer changes.",
            named(s)
        ))),
    }
}

/// Refuses `person` changing card `r` unless they proposed it or own its space.
fn proposer_or_owner(r: &Record, p: &Payload, person: &User, access: &Access) -> Result<()> {
    if r.caller_id == person.id || access.role(&p.space) == Some(Role::Owner) {
        return Ok(());
    }
    Err(bad(format!(
        "Only who proposed this card, or an owner of {}, may change or discard it.",
        p.space
    )))
}

/// `/console/card/propose`: a person proposes a card from the console.
pub async fn propose(env: &Env, person: &User, body: &Value) -> Result<Value> {
    let from = body["from"].as_str().unwrap_or_default();
    let asked = Asked {
        by: person.name.clone(),
        via: if from.starts_with("Settings") {
            "settings"
        } else {
            "console"
        }
        .into(),
        from: None,
    };
    let mut p = proposal(body, asked).map_err(bad)?;
    let access = membership::access(env, &person.id).await?;
    placed(&access, &mut p)?;
    let (r, _) = create(env, &person.id, &p).await?;
    Ok(json!({ "card": view_now(env, &r, &access).await? }))
}

/// `/console/card/update`: who proposed a card, or an owner of its space, replaces its writes;
/// its checks go with them.
pub async fn update(env: &Env, person: &User, body: &Value) -> Result<Value> {
    let id = body["id"].as_str().unwrap_or_default();
    let (r, mut p) = load(env, id).await?;
    let access = require(env, person, &p.space, Role::Operator).await?;
    proposer_or_owner(&r, &p, person, &access)?;
    still_open(&r, &p)?;
    let writes = parse_writes(&body["writes"]).map_err(bad)?;
    let problems = space_problems(&access, &p.space, &writes);
    if !problems.is_empty() {
        return Err(bad(problems.join(" ")));
    }
    replace_writes(&mut p, writes);
    let r = put(env, &r, &p).await?;
    Ok(json!({ "card": view_now(env, &r, &access).await? }))
}

/// `/console/card/check`: for each write, binds its change (a secret's with its value from
/// `values`), asks the person's role, then probes it. Keeps the checks, `checked`, and a
/// secret's SHA-256; the value itself is used here and dropped.
pub async fn check(cx: &Context<'_>, person: &User, body: &Value) -> Result<Value> {
    let env = cx.env;
    let id = body["id"].as_str().unwrap_or_default();
    let (r, mut p) = load(env, id).await?;
    let access = require(env, person, &p.space, Role::Operator).await?;
    still_open(&r, &p)?;
    let approve = console_write::action(APPROVE).ok_or_else(|| bad("no card-approve"))?;
    let values = approve
        .change(&json!({ "values": body["values"] }), Step::Finish)
        .map_err(bad)?;
    let mut writes = Vec::with_capacity(p.writes.len());
    let mut checks = Vec::new();
    let mut seen = Vec::new();
    for (i, w) in p.writes.iter().enumerate() {
        let n = i + 1;
        let a = card_action(&w.action).map_err(bad)?;
        let secret = needs_secret(a, &w.target);
        let raw = if secret {
            values["values"][i.to_string()].clone()
        } else if a.id == console_write::MAIL_BACKFILL_START {
            if !values["values"][i.to_string()].is_null() {
                return Err(bad("A Proton Mail export does not take a password."));
            }
            json!({})
        } else {
            // What the platform bound at the last check is bound again now.
            let mut c = w.change.clone();
            if let Some(o) = c.as_object_mut() {
                o.remove("link_digest");
            }
            c
        };
        if secret && raw.is_null() {
            return Err(bad(format!(
                "Type the value for write {n} ({}) to check it.",
                a.title
            )));
        }
        let change = if a.id == console_write::MAIL_BACKFILL_START && !secret {
            raw
        } else {
            console_write::checked_change(cx, a, &w.target, &raw, Step::Finish)
                .await
                .map_err(|e| bad(format!("Write {n} ({}): {e}", a.title)))?
        };
        let live = console_write::Write {
            action: a,
            target: w.target.clone(),
            change,
            person,
        };
        console_write::check_person(cx, &live).await?;
        checks.extend(probed(console_write::probe(cx, &live).await, &mut seen));
        let kept = if secret {
            json!({ "digest": console_write::secret_digest(&live.change) })
        } else {
            live.change
        };
        writes.push(Write {
            action: w.action.clone(),
            target: w.target.clone(),
            change: kept,
        });
    }
    p.checked = Some(writes_digest(&writes));
    p.writes = writes;
    p.checks = Some(checks);
    let r = put(env, &r, &p).await?;
    Ok(json!({ "card": view_now(env, &r, &access).await? }))
}

/// `/console/card/discard`: who proposed a card, or an owner of its space, ends it before it is
/// approved. No passkey: nothing changes.
pub async fn discard(env: &Env, person: &User, body: &Value) -> Result<Value> {
    let id = body["id"].as_str().unwrap_or_default();
    let (r, p) = load(env, id).await?;
    let access = membership::access(env, &person.id).await?;
    proposer_or_owner(&r, &p, person, &access)?;
    still_open(&r, &p)?;
    let done = directory(
        env,
        "approval.card_discard",
        json!({ "id": id, "note": format!("discarded by {}", person.name) }),
    )
    .await?;
    if let Some(why) = done["refused"].as_str() {
        return Err(bad(why.to_string()));
    }
    Ok(json!({ "ok": true }))
}

/// `card-approve`'s role at `begin` and `finish`: operator or above on the card's space, so a
/// viewer is refused before the passkey; the kind's own role (A10) is asked by [`approve`].
pub async fn check_approver(env: &Env, person: &User, id: &str) -> Result<()> {
    let (_, p) = load(env, id).await?;
    require(env, person, &p.space, Role::Operator).await?;
    Ok(())
}

/// Card `id` read now, refused unless it is ready and `person` may approve it, with the
/// changes `values` give its writes.
async fn approvable(
    env: &Env,
    person: &User,
    id: &str,
    values: &Value,
) -> Result<(Record, Payload, Access, Vec<Value>)> {
    let (r, p) = load(env, id).await?;
    let access = membership::access(env, &person.id).await?;
    if let Some(why) = approver_refusal(&p.space, p.who, access.role(&p.space)) {
        return Err(bad(why));
    }
    let s = state_now(env, &r).await?.unwrap_or(State::Expired);
    if s != State::Ready {
        return Err(bad(format!(
            "This card is {}, not ready: it is approved once its checks pass and nothing it \
             waits for is left.",
            named(s)
        )));
    }
    let changes = approved_changes(&p, values).map_err(bad)?;
    Ok((r, p, access, changes))
}

/// `card-approve` at `begin`: refuses before the passkey what `finish` would refuse.
pub async fn approve_check(env: &Env, w: &console_write::Write<'_>) -> Result<Value> {
    approvable(env, w.person, w.text(), &w.change["values"]).await?;
    Ok(Value::Null)
}

/// `card-approve` at `finish`, the person's passkey just checked against the card's digest:
/// decides the card, makes each write in order as the approving person, stopping at the first
/// that fails, and records the outcome, never a revealed value or a secret. Answers
/// `{message, card, reveal?}`; `reveal` is what a write answered to be shown once.
pub async fn approve(cx: &Context<'_>, w: &console_write::Write<'_>) -> Result<Value> {
    let env = cx.env;
    let person = w.person;
    let id = w.text();
    let (r, p, access, changes) = approvable(env, person, id, &w.change["values"]).await?;
    // The digest the state was read with: a card changed since is refused here.
    let decided = directory(
        env,
        "approval.decide",
        json!({ "id": id, "approve": true, "digest": r.digest, "person_id": person.id }),
    )
    .await?;
    if let Some(why) = decided["refused"].as_str() {
        return Err(bad(why.to_string()));
    }
    let claimed = directory(env, "approval.claim", json!({ "id": id, "tool": RUN })).await?;
    if let Some(why) = claimed["refused"].as_str() {
        return Err(bad(why.to_string()));
    }
    let mut made = Vec::new();
    let mut reveal = None;
    let mut failed = None;
    for (write, change) in p.writes.iter().zip(changes) {
        let a = match card_action(&write.action) {
            Ok(a) => a,
            Err(why) => {
                failed = Some(why);
                break;
            }
        };
        let live = console_write::Write {
            action: a,
            target: write.target.clone(),
            change,
            person,
        };
        let done = match console_write::check_person(cx, &live).await {
            Ok(()) if a.id == console_write::MAIL_BACKFILL_START => {
                console_write::start_mail_backfill(cx, &live, id).await
            }
            Ok(()) if a.id == console_write::MAIL_REPARSE => {
                let instance = live.target["instance"].as_str().unwrap_or_default();
                let after = live.target["after"].as_str();
                crate::mail_backfill::reparse(cx, instance, after, id)
                    .await
                    .map(|data| json!({"message":"Retained email reparse queued.", "data":data}))
            }
            Ok(()) => console_write::make(cx, &live).await,
            Err(e) => Err(e),
        };
        match done {
            Ok(answer) => {
                if reveal.is_none() && answer["reveal"].is_object() {
                    reveal = Some(answer["reveal"].clone());
                }
                made.push(answer);
            }
            Err(e) => {
                failed = Some(e.to_string());
                break;
            }
        }
    }
    let titles: Vec<&str> = p
        .writes
        .iter()
        .map(|w| console_write::action(&w.action).map_or(w.action.as_str(), |a| a.title))
        .collect();
    let actions: Vec<&str> = p.writes.iter().map(|w| w.action.as_str()).collect();
    let summary = apply_summary(&titles, &made, failed.as_deref());
    let mut outcome = json!({ "id": id, "summary": summary });
    match &failed {
        Some(why) => outcome["error"] = json!(why),
        None => outcome["answer"] = kept_answer(&actions, &made),
    }
    let ended = directory(env, "approval.outcome", outcome).await?;
    let r: Record = serde_json::from_value(ended["record"].clone()).unwrap_or(r);
    let message = match &failed {
        None => format!("Approved. {summary}"),
        Some(_) => format!("Approved, but the apply stopped. {summary}"),
    };
    let mut out = json!({ "message": message, "card": view_now(env, &r, &access).await? });
    if let Some(reveal) = reveal {
        out["reveal"] = reveal;
    }
    Ok(out)
}

/// The open cards, and those ended in the last day, that `person` may see (viewer or above on
/// their space), of `space` only when given: `app_cards`, and the timeline's pinned cards.
pub async fn for_person(env: &Env, person: &User, space: Option<&str>) -> Result<Vec<View>> {
    let access = membership::access(env, &person.id).await?;
    let since = now().saturating_sub(ENDED_SHOWN_MS);
    let got = directory(env, "approval.cards", json!({ "since_ms": since })).await?;
    let mut cards: Vec<Record> = serde_json::from_value(got["cards"].clone()).unwrap_or_default();
    if let Some(space) = space {
        let space = access.concerned(Some(space)).unwrap_or_default();
        cards.retain(|r| payload_of(r).is_some_and(|p| p.space == space));
    }
    let waited: Vec<String> = cards
        .iter()
        .filter_map(payload_of)
        .flat_map(|p| p.waits)
        .collect();
    let known = records(env, &waited, &cards).await?;
    Ok(views(&cards, &known, &access, now()))
}

/// `app_cards {space?}`.
pub async fn app_cards(env: &Env, person: &User, args: &Value) -> Result<Value> {
    let space = args["space"].as_str().filter(|s| !s.is_empty());
    Ok(crate::to_value(for_person(env, person, space).await?))
}

/// The `card_propose` tool.
pub fn propose_tool() -> pigeon_core::mcp::Tool {
    pigeon_core::mcp::Tool {
        name: PROPOSE_TOOL,
        description: "Ask the person for a change to a space as an approval card on the console's \
                      Home: one console write (`action`, its `target` and, when you know it, its \
                      `change`; the person types any secret). To import a historical mailbox, use \
                      `data-mail-backfill-start` with target `{instance, account}` and omit change. \
                      The card is \
                      checked on the server and the person approves it with their passkey; \
                      nothing changes until then. Answers the card's id; `approvals_status \
                      {\"id\"}` answers where it stands (draft, failed, waiting, ready, \
                      applying, done, broken, denied or expired).",
        input_schema: json!({
            "type": "object",
            "properties": {
                "instance": { "type": "string", "description": "The space the change is about." },
                "action": { "type": "string", "description": "A console write made through a card, such as `data-ingest-connection-key-set` or `instance-put`." },
                "target": {
                    "type": ["string", "object"],
                    "additionalProperties": true,
                    "description": "The write's target: an id, or the object the action takes."
                },
                "change": {
                    "type": "object",
                    "additionalProperties": true,
                    "description": "The write's change, when you know it; leave it out for a secret."
                },
                "title": { "type": "string", "description": "A short title for the person." },
                "why": { "type": "string", "description": "One or two sentences: why the change is needed now." }
            },
            "required": ["instance", "action", "target"]
        }),
    }
}

/// `card_propose`'s arguments as a proposal, asked by the agent `by` (in `run`, when it runs
/// in one). Pure.
pub fn agent_proposal(
    args: &Value,
    by: &str,
    run: Option<&str>,
) -> std::result::Result<Payload, String> {
    if let Some(k) = args.as_object().and_then(|o| {
        o.keys().find(|k| {
            !matches!(
                k.as_str(),
                "instance" | "action" | "target" | "change" | "title" | "why"
            )
        })
    }) {
        return Err(format!("card_propose has no argument `{k}`."));
    }
    let body = json!({
        "space": args["instance"],
        "title": args["title"],
        "why": args["why"],
        "writes": [{ "action": args["action"], "target": args["target"], "change": args["change"] }],
    });
    let asked = Asked {
        by: by.to_string(),
        via: "agent".into(),
        from: crate::users::run_label(run).map(|r| format!("run {r}")),
    };
    proposal(&body, asked)
}

/// `card_propose`: an agent asks the person for a change; the card waits on Home. A caller
/// acting for a person needs operator or above on the space, as that person.
pub async fn propose_by_agent(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("card_propose needs a known caller."))?;
    let mut p = agent_proposal(args, &caller.user.name, caller.run.as_deref()).map_err(bad)?;
    // Every card is placed on its space; an agent with no person behind it has no role, and
    // its tool call has passed the policy, so only one acting for a person is asked theirs.
    match crate::users::person_of(caller) {
        Some(person) => placed(&membership::access(cx.env, &person.id).await?, &mut p)?,
        None => located(&membership::access(cx.env, &caller.user.id).await?, &mut p)?,
    }
    let (r, existing) = create(cx.env, &caller.user.id, &p).await?;
    let state = state_now(cx.env, &r).await?.unwrap_or(State::Draft);
    Ok(json!({
        "id": r.id,
        "state": state,
        "existing": existing,
        "message": format!(
            "Card `{id}` waits for the person on the console's Home{already}: they decide on \
             it there, and approve it with their passkey; nothing changes until then. \
             `approvals_status {{\"id\": \"{id}\"}}` reports where it stands. Do not propose it \
             again.",
            id = r.id,
            already = if existing { " (it was already open)" } else { "" },
        ),
    }))
}
