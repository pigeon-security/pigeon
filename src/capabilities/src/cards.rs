//! Approval cards (docs/plans/console-approvals-home.md): every console change that is not a
//! one-click action is proposed as a card, checked on the server, approved once with the
//! person's passkey, then made by the existing `write_make` of each write it holds.
//!
//! This module holds the contract the server, the console and the smoke suite share: a card's
//! stored payload ([`Payload`]), what reads answer ([`View`]), and one check ([`Check`]). The
//! console fixtures `console/web/fixtures/card.*.json` are recorded [`View`]s, and the smoke
//! suite checks them against these types. Change both together.
//!
//! Below the types: the pure rules (a proposal read and checked, a card's digest, its computed
//! [`State`], who may approve it, its [`View`]), then the steps the console's routes, the
//! `card-approve` write, `app_cards`, the timeline and the `card_propose` tool take. The
//! Directory keeps each card as an approval record of kind [`KIND`]: its `payload` a [`Payload`],
//! its `digest` [`digest`]'s, so a passkey bound to the record covers exactly its writes and
//! checks. A secret is never kept before approval: a write keeps its SHA-256 only (A9).

use pigeon_core::approval::{self, Record, RunStatus, State as Stage, canonical};
use pigeon_core::oauth::hash;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use worker::Result;

use crate::console::write::{self as console_write, Action, Change, Step, Target};
use crate::membership::{self, Access, Need, Role};

mod steps;
pub use steps::*;

/// The approval kind a card is stored as (`pigeon_core::approval::Kind::Other`).
pub const KIND: &str = approval::CARD;

/// What sort of change a card is. Decides its icon-free label in Needs you and who may approve
/// it by default ([`Kind::who`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A key, token or secret: set, replace or register.
    Credential,
    /// Linking, relinking or unlinking a Cloudflare account.
    Link,
    /// An instance record change: enable, configure, upgrade, disable, a federation grant,
    /// email forwarding.
    Record,
    /// A plan to apply to an account.
    Plan,
    /// An ingest run.
    Ingest,
    /// People, passkeys, apps, tokens and invites.
    Access,
    /// A platform setting on the home space: model defaults, agent limits, landing approval,
    /// Apple signing.
    Setting,
}

impl Kind {
    /// The words Needs you shows before a card's title.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Credential => "Credential",
            Kind::Link => "Cloudflare link",
            Kind::Record => "Record change",
            Kind::Plan => "Plan",
            Kind::Ingest => "Ingest run",
            Kind::Access => "Access",
            Kind::Setting => "Platform setting",
        }
    }

    /// Who may approve a card of this kind, by default (the plan's delegate decision): an
    /// operator for ingest runs and plans, else only an owner.
    pub fn who(self) -> Who {
        match self {
            Kind::Ingest | Kind::Plan => Who::Operator,
            _ => Who::Owner,
        }
    }
}

/// The least role on the card's space that may approve it (docs/plans/membership.md).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    Owner,
    Operator,
}

/// A check's result.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warn,
    Fail,
    /// Not run yet: it waits for another card, or for the person (an OAuth return).
    Pending,
}

/// One check of a card, as `write_probe` answers it and the card keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Check {
    /// Stable within its write, such as `format`, `authorize`, `read-prefix`.
    pub id: String,
    /// A few words: "Read the approved bucket prefix".
    pub label: String,
    pub status: Status,
    /// One plain sentence: what was asked and what it means.
    pub text: String,
    /// The provider's own answer, verbatim and short: "401 unauthorized · \"not entitled\"".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl Check {
    pub fn new(id: &str, label: &str, status: Status, text: impl Into<String>) -> Self {
        Check {
            id: id.into(),
            label: label.into(),
            status,
            text: text.into(),
            code: None,
        }
    }

    pub fn code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

/// One write a card makes, in order: a `console::write::ACTIONS` id, its target, and its change
/// as bound (a secret as `{digest}` only, never its value).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Write {
    pub action: String,
    pub target: Value,
    /// Null while the card is a draft that waits for the person's input.
    #[serde(default)]
    pub change: Value,
}

/// Who asked for a card, and from where.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Asked {
    /// The person's or the agent's name.
    pub by: String,
    /// `settings` (Change… in the console), `agent` (`card_propose`), `run` (a run asked for
    /// the next step), or `console` (anything else in the console).
    pub via: String,
    /// Where in the console, or which session: "Settings › Data › Ingest".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// A card as the Directory keeps it, in its approval record's `payload`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Payload {
    /// The instance (space) it is about.
    pub space: String,
    pub kind: Kind,
    pub title: String,
    pub why: String,
    pub asked: Asked,
    pub writes: Vec<Write>,
    /// Null until checked.
    #[serde(default)]
    pub checks: Option<Vec<Check>>,
    /// The digest of `writes` the checks were run for; a changed write needs new checks.
    #[serde(default)]
    pub checked: Option<String>,
    /// What the apply does, in order, for the card to show before and during it.
    pub steps: Vec<String>,
    /// Ids of cards that must be done before this one can be approved.
    #[serde(default)]
    pub waits: Vec<String>,
    pub who: Who,
}

/// Where a card stands, as reads answer it. Computed from the approval record and its payload.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Waits for input, or has not been checked since its writes changed.
    Draft,
    /// A check failed; the card keeps the answers until it is checked again.
    Failed,
    /// Waits for other cards to be done.
    Waiting,
    /// Checked, nothing failed: waits for a passkey.
    Ready,
    /// Approved; its writes are being made.
    Applying,
    Done,
    /// Its apply failed: the outcome says why.
    Broken,
    Denied,
    Expired,
}

/// An input a card needs from the person before it can be checked, drawn by the console.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Input {
    /// The write it goes into, by index in `writes`.
    pub write: usize,
    /// `secret` (sent at check and again at approve, never stored), `text`, `number`, `toggle`,
    /// `choice` or `multi` (several of `choices`).
    pub kind: String,
    /// Where the value goes: dotted in the change, or under `target.` for a target field.
    pub path: String,
    pub label: String,
    #[serde(default)]
    pub hint: String,
    /// A regular expression the value must match, checked in the browser and on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default)]
    pub required: bool,
    /// The current value (never for a secret).
    #[serde(default)]
    pub value: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// A card waited for, as the waiting card shows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Wait {
    pub id: String,
    pub title: String,
    pub state: State,
}

/// A card as `app_cards` and `timeline_list`'s pinned rows answer it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct View {
    pub id: String,
    pub space: String,
    pub kind: Kind,
    /// [`Kind::label`].
    pub label: String,
    pub title: String,
    pub why: String,
    pub asked: Asked,
    pub state: State,
    pub who: Who,
    /// Whether the person reading may approve it now (role, and the card is ready).
    pub may_approve: bool,
    /// Each write with its action's title, secrets as their digest only.
    pub writes: Vec<WriteView>,
    pub inputs: Vec<Input>,
    /// Null until checked.
    pub checks: Option<Vec<Check>>,
    pub steps: Vec<String>,
    pub waits: Vec<Wait>,
    /// While applying or once ended: `{status, summary, error, finished_ms}`.
    #[serde(default)]
    pub outcome: Value,
    pub created_ms: i64,
    pub expires_ms: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WriteView {
    pub action: String,
    /// The action's title: "Set a bucket connection credential".
    pub title: String,
    pub target: Value,
    /// Redacted: a secret shows as `{digest}`.
    pub change: Value,
}

/// [`crate::Capability::write_probe`]'s default: `write_check`'s answer as checks.
pub fn probe_default(checked: Result<Value>) -> Value {
    let checks = match checked {
        Err(e) => vec![Check::new("check", "Check", Status::Fail, e.to_string())],
        Ok(v) => match v.get("errors") {
            Some(errors) => {
                let words: Vec<String> = match errors {
                    Value::Array(a) => a
                        .iter()
                        .map(|e| {
                            e.get("message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    e.as_str().map_or_else(|| e.to_string(), str::to_string)
                                })
                        })
                        .collect(),
                    other => vec![
                        other
                            .as_str()
                            .map_or_else(|| other.to_string(), str::to_string),
                    ],
                };
                words
                    .into_iter()
                    .enumerate()
                    .map(|(i, w)| Check::new(&format!("check-{i}"), "Check", Status::Fail, w))
                    .collect()
            }
            None => vec![Check::new(
                "check",
                "Check",
                Status::Ok,
                "The write's own check passed.",
            )],
        },
    };
    json!({ "checks": checks })
}

// ---- The rules (pure) ----

/// The console write that approves a card with the person's passkey (A4).
pub const APPROVE: &str = "card-approve";
/// The tool an agent proposes a card with.
pub const PROPOSE_TOOL: &str = "card_propose";
/// What a card's apply is claimed as, in its record's outcome.
pub const RUN: &str = "card";
/// How long a card waits for its person: as an instance draft does.
pub const TTL_MS: i64 = approval::INSTANCE_DRAFT_TTL_MS;
/// The most cards one caller may have open at once: well above what a person proposes from
/// Settings in one sitting, below what a runaway agent could fill the Directory with.
pub const MAX_OPEN_PER_CALLER: usize = 50;
/// How long an ended card stays on Home and in `app_cards`.
pub const ENDED_SHOWN_MS: i64 = 24 * 60 * 60 * 1000;
/// The most cards one card waits for.
pub const MAX_WAITS: usize = 8;
/// The longest title or `from`, in characters.
pub const TITLE_MAX: usize = 200;
/// The longest `why`, in characters.
pub const WHY_MAX: usize = 2000;

/// The digest of a card's writes: what its checks were run for (`checked`).
pub fn writes_digest(writes: &[Write]) -> String {
    hash(&canonical(&json!(writes)))
}

/// The digest a card's record is kept under and its passkey signs: of its writes (a secret by
/// its SHA-256) and its checks (A4).
pub fn digest(p: &Payload) -> String {
    hash(&canonical(
        &json!({ "writes": p.writes, "checks": p.checks }),
    ))
}

/// The field of a card record's `summary` that holds its [`key`]. Not named `key`: a summary
/// is redacted, and every field whose name says key, token, secret or value is hidden.
pub const REQUEST: &str = "request";

/// What makes two cards the same request: their space, and their writes' actions and targets
/// in order. Change… twice on one value opens the card already open for it.
pub fn key(space: &str, writes: &[Write]) -> String {
    let writes: Vec<Value> = writes.iter().map(|w| json!([w.action, w.target])).collect();
    hash(&canonical(&json!({ "space": space, "writes": writes })))
}

/// The action `id`, when it is made through a card.
pub fn card_action(id: &str) -> std::result::Result<&'static Action, String> {
    let a = console_write::action(id).ok_or_else(|| format!("There is no change `{id}`."))?;
    if a.card.is_none() {
        return Err(format!(
            "`{id}` is a one-click action: make it from its own button, not through a card."
        ));
    }
    Ok(a)
}

/// `raw` as a write's change as a card keeps it before checks: null while it waits for the
/// person, else the action's checked change. A secret's change is always null here: its value
/// is never kept before approval, and its digest is taken when it is checked.
pub fn kept_change(a: &Action, raw: &Value) -> std::result::Result<Value, String> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    if a.change == Change::Secret {
        if raw.get("value").is_some() {
            return Err(
                "A secret's value is never kept before approval: leave the change empty and type \
                 the value when the card is checked."
                    .into(),
            );
        }
        return Ok(Value::Null);
    }
    a.change(raw, Step::Finish)
}

/// `raw` as a card's writes: 1 to [`console_write::MAX_CARD_WRITES`] of
/// `{action, target, change?}`, each a card action with a target it takes.
pub fn parse_writes(raw: &Value) -> std::result::Result<Vec<Write>, String> {
    let list = raw
        .as_array()
        .filter(|l| (1..=console_write::MAX_CARD_WRITES).contains(&l.len()))
        .ok_or_else(|| {
            format!(
                "A card makes 1 to {} writes: `writes` is a list of {{action, target, change}}.",
                console_write::MAX_CARD_WRITES
            )
        })?;
    if list.len() != 1
        && list
            .iter()
            .any(|w| w["action"] == console_write::MAIL_BACKFILL_START)
    {
        return Err("A historical mailbox import needs its own approval card.".into());
    }
    list.iter()
        .enumerate()
        .map(|(i, w)| {
            let n = i + 1;
            let o = w
                .as_object()
                .ok_or_else(|| format!("Write {n} is not {{action, target, change}}."))?;
            if let Some(k) = o
                .keys()
                .find(|k| !matches!(k.as_str(), "action" | "target" | "change"))
            {
                return Err(format!("Write {n} has no field `{k}`."));
            }
            let a = card_action(w["action"].as_str().unwrap_or_default())?;
            let target = a
                .target(&w["target"])
                .map_err(|e| format!("Write {n}: {e}."))?;
            let change = kept_change(a, &w["change"]).map_err(|e| format!("Write {n}: {e}"))?;
            Ok(Write {
                action: a.id.to_string(),
                target,
                change,
            })
        })
        .collect()
}

/// The default kind of a card making `writes`: its first write's.
pub fn default_kind(writes: &[Write]) -> Kind {
    writes
        .first()
        .and_then(|w| console_write::action(&w.action))
        .and_then(|a| a.card)
        .unwrap_or(Kind::Record)
}

/// Who approves a card of `kind` making `writes`: the strictest of its kind's and each write's
/// own kind's, so a kind given by the proposer never lowers who approves a write.
pub fn who_of(kind: Kind, writes: &[Write]) -> Who {
    let owner = kind.who() == Who::Owner
        || writes.iter().any(|w| {
            console_write::action(&w.action)
                .and_then(|a| a.card)
                .is_none_or(|k| k.who() == Who::Owner)
        });
    if owner { Who::Owner } else { Who::Operator }
}

/// A target as a few words: an id, else its instance and name.
fn target_text(target: &Value) -> String {
    match target {
        Value::String(s) => s.clone(),
        v => [&v["instance"], &v["name"], &v["site"], &v["account"]]
            .into_iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" / "),
    }
}

/// The title of a card making `writes`, when none is given.
pub fn default_title(writes: &[Write]) -> String {
    let title = |w: &Write| {
        let t = console_write::action(&w.action).map_or(w.action.as_str(), |a| a.title);
        match target_text(&w.target) {
            s if s.is_empty() => t.to_string(),
            s => format!("{t}: {s}"),
        }
    };
    match writes {
        [] => "A change".into(),
        [one] => title(one),
        [first, rest @ ..] => format!("{} and {} more", title(first), rest.len()),
    }
}

/// The steps of a card making `writes`: each write's title, in order.
pub fn default_steps(writes: &[Write]) -> Vec<String> {
    writes
        .iter()
        .map(|w| {
            console_write::action(&w.action)
                .map_or_else(|| w.action.clone(), |a| a.title.to_string())
        })
        .collect()
}

/// `v` as text of at most `max` characters, with no control characters but newlines.
fn words(v: &Value, what: &str, max: usize) -> std::result::Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let t = s.trim();
            if t.chars().count() > max || t.chars().any(|c| c.is_control() && c != '\n') {
                return Err(format!(
                    "`{what}` is at most {max} characters of plain text."
                ));
            }
            Ok((!t.is_empty()).then(|| t.to_string()))
        }
        _ => Err(format!("`{what}` is text.")),
    }
}

/// A proposal (`/console/card/propose`'s body) as the card it makes, asked by `asked`:
/// `{space, kind?, title?, why?, writes, waits?, from?}`. Its kind, title, steps and who default
/// from its writes. That its writes are about its space is [`space_problems`]'s to say.
pub fn proposal(body: &Value, mut asked: Asked) -> std::result::Result<Payload, String> {
    let o = body
        .as_object()
        .ok_or("A proposal is {space, writes, kind?, title?, why?, waits?, from?}.")?;
    if let Some(k) = o.keys().find(|k| {
        !matches!(
            k.as_str(),
            "space" | "kind" | "title" | "why" | "writes" | "waits" | "from"
        )
    }) {
        return Err(format!("A proposal has no field `{k}`."));
    }
    let space = body["space"]
        .as_str()
        .map(str::trim)
        .filter(|s| console_write::instance_like(s))
        .ok_or("Name the space the card is about: `space`, an instance's id.")?;
    let writes = parse_writes(&body["writes"])?;
    let kind = match &body["kind"] {
        Value::Null => default_kind(&writes),
        k => serde_json::from_value(k.clone()).map_err(|_| {
            "`kind` is credential, link, record, plan, ingest, access or setting.".to_string()
        })?,
    };
    let title =
        words(&body["title"], "title", TITLE_MAX)?.unwrap_or_else(|| default_title(&writes));
    let why = words(&body["why"], "why", WHY_MAX)?.unwrap_or_default();
    if let Some(from) = words(&body["from"], "from", TITLE_MAX)? {
        asked.from = Some(from);
    }
    let waits = match &body["waits"] {
        Value::Null => Vec::new(),
        Value::Array(ids) if ids.len() <= MAX_WAITS => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .filter(|id| console_write::id_like(id))
                    .map(str::to_string)
                    .ok_or_else(|| "Each of `waits` is a card's id.".to_string())
            })
            .collect::<std::result::Result<Vec<_>, _>>()?,
        _ => return Err(format!("`waits` lists at most {MAX_WAITS} cards' ids.")),
    };
    Ok(Payload {
        space: space.to_string(),
        kind,
        who: who_of(kind, &writes),
        steps: default_steps(&writes),
        title,
        why,
        asked,
        writes,
        checks: None,
        checked: None,
        waits,
    })
}

/// Replaces a card's writes (`/console/card/update`): its checks go, so it is a draft again.
pub fn replace_writes(p: &mut Payload, writes: Vec<Write>) {
    p.who = who_of(p.kind, &writes);
    p.steps = default_steps(&writes);
    p.writes = writes;
    p.checks = None;
    p.checked = None;
}

/// The space `a` on `target` is about, as `access` resolves it: the instance it names, else
/// the home instance (a platform-wide write, or a person's own).
pub fn write_space(access: &Access, a: &Action, target: &Value) -> Option<String> {
    match membership::write_need(a, target) {
        Need::On(instance, _) => access.concerned(instance.as_deref()),
        Need::Own if a.target == Target::Instance => access.concerned(target.as_str()),
        Need::Own | Need::Approval => access.concerned(None),
    }
}

/// Why `writes` do not belong on a card about `space`: each must be about that space, so the
/// person who approves it (A10, by their role there) approves only what is theirs to.
pub fn space_problems(access: &Access, space: &str, writes: &[Write]) -> Vec<String> {
    writes
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            let a = console_write::action(&w.action)?;
            let about = write_space(access, a, &w.target)?;
            (about != space).then(|| {
                format!(
                    "Write {} ({}) is about {about}, not {space}: propose it on a card of its own.",
                    i + 1,
                    a.title
                )
            })
        })
        .collect()
}

/// A card's payload, from its record; `None` for a record that is not a card.
pub fn payload_of(r: &Record) -> Option<Payload> {
    (r.kind.name() == KIND)
        .then(|| serde_json::from_value(r.payload.clone()).ok())
        .flatten()
}

/// Where card `r` with payload `p` stands at `now_ms` (the plan's table, "State"); `done` says
/// whether a card it waits for is done. A `pending` check (one that waits for the person, such
/// as an OAuth return) keeps it a draft, never `ready`.
pub fn state(r: &Record, p: &Payload, done: &dyn Fn(&str) -> bool, now_ms: i64) -> State {
    if let Some(o) = &r.outcome {
        return match o.status {
            RunStatus::Running => State::Applying,
            RunStatus::Done => State::Done,
            RunStatus::Failed => State::Broken,
        };
    }
    match r.state {
        Stage::Denied => return State::Denied,
        Stage::Expired => return State::Expired,
        Stage::Used => return State::Done,
        _ if approval::is_stale(r, now_ms) => return State::Expired,
        Stage::Approved => return State::Applying,
        Stage::Pending => {}
    }
    let current = p.checked.as_deref() == Some(writes_digest(&p.writes).as_str());
    let Some(checks) = p
        .checks
        .as_ref()
        .filter(|_| current && p.writes.iter().all(|w| !w.change.is_null()))
    else {
        return State::Draft;
    };
    if checks.iter().any(|c| c.status == Status::Fail) {
        return State::Failed;
    }
    if p.waits.iter().any(|id| !done(id)) {
        return State::Waiting;
    }
    if checks.is_empty() || checks.iter().any(|c| c.status == Status::Pending) {
        return State::Draft;
    }
    State::Ready
}

/// Why a person with `role` on `space` may not approve a card approved by `who` (A10), as a
/// sentence: an owner may, and an operator for an ingest or plan card.
pub fn approver_refusal(space: &str, who: Who, role: Option<Role>) -> Option<String> {
    let ok = match role {
        Some(Role::Owner) => true,
        Some(Role::Operator) => who == Who::Operator,
        _ => false,
    };
    (!ok).then(|| match who {
        Who::Owner => format!("Only an owner of {space} may approve this card."),
        Who::Operator => format!("Only an operator or owner of {space} may approve this card."),
    })
}

/// Whether a person with `role` on a card's space may approve it now: it is `ready`, and their
/// role is enough for `who`.
pub fn may_approve(state: State, who: Who, role: Option<Role>) -> bool {
    state == State::Ready && approver_refusal("", who, role).is_none()
}

/// The label of a secret's input.
fn secret_label(a: &Action) -> &'static str {
    match a.target {
        Target::IngestConnection => "Application key",
        Target::DigitalOceanTeam | Target::IngestComputeStore => "Token",
        Target::Instance => "Key",
        _ => "Secret value",
    }
}

/// What the person fills in for `writes`: a secret's value for each secret write, and the one
/// obvious field of a few others; none where the change is not one value.
pub fn inputs(writes: &[Write]) -> Vec<Input> {
    let mut out = Vec::new();
    for (i, w) in writes.iter().enumerate() {
        let Some(a) = console_write::action(&w.action) else {
            continue;
        };
        let input = |kind: &str, path: &str, label: &str, hint: &str| Input {
            write: i,
            kind: kind.into(),
            path: path.into(),
            label: label.into(),
            hint: hint.into(),
            pattern: None,
            required: true,
            value: if kind == "secret" {
                Value::Null
            } else {
                w.change[path].clone()
            },
            choices: Vec::new(),
        };
        if a.id == console_write::MAIL_BACKFILL_START {
            let field = |kind: &str, key: &str, label: &str, hint: &str| {
                let mut field = input(kind, &format!("target.{key}"), label, hint);
                field.value = w.target[key].clone();
                field
            };
            out.push(field(
                "text",
                "account",
                "Mailbox username",
                "The provider’s sign-in name.",
            ));
            let mut provider = field(
                "choice",
                "provider",
                "Email provider",
                "Import the historical Inbox into this space.",
            );
            provider.choices = pigeon_ingest::mail_backfill::PROVIDERS
                .map(str::to_string)
                .to_vec();
            out.push(provider);
            out.push(field(
                "toggle",
                "dry_run",
                "Dry run",
                "Checks byte matches and writes a run audit without storing email or attachment payloads.",
            ));
            out.push(field(
                "text",
                "export_prefix",
                "Proton Mail export prefix",
                "Stage the Inbox .eml files and manifest.jsonl in the private Data bucket under a prefix such as mail-exports/example/.",
            ));
            out.push(input(
                "secret",
                "value",
                "App password",
                "Use an app password from the selected provider. The worker tests the login when the approved import starts.",
            ));
            continue;
        }
        match a.change {
            Change::Secret => out.push(input(
                "secret",
                "value",
                secret_label(a),
                "Sent to check it and again with your passkey; pigeon keeps only its SHA-256 until then.",
            )),
            Change::Days => out.push(input("number", "days", "Days it lives", "")),
            Change::Admin => out.push(input("toggle", "admin", "Admin", "")),
            Change::Visitor => out.push(input("text", "name", "Name", "")),
            Change::Rev => out.push(input("text", "rev", "Commit or branch", "")),
            Change::Note => out.push(input("text", "text", "Note", "")),
            Change::Member => {
                let mut role = input("choice", "role", "Role", "");
                role.choices = ["owner", "operator", "viewer", "none"]
                    .map(str::to_string)
                    .to_vec();
                out.push(role);
            }
            _ => {}
        }
    }
    out
}

/// A write's change as reads show it: a secret, or a record, by its digest.
pub fn shown_change(a: Option<&Action>, change: &Value) -> Value {
    match a {
        _ if change.is_null() => Value::Null,
        Some(a) if a.id == console_write::MAIL_BACKFILL_START && change == &json!({}) => json!({}),
        Some(a) if a.change == Change::Secret => json!({ "digest": change["digest"] }),
        Some(a) => a.bound(change),
        None => Value::Null,
    }
}

/// Card `r` (payload `p`) as a reader with `role` on its space sees it, in `state`, with
/// `waits` resolved.
pub fn view(r: &Record, p: &Payload, state: State, role: Option<Role>, waits: Vec<Wait>) -> View {
    View {
        id: r.id.clone(),
        space: p.space.clone(),
        kind: p.kind,
        label: p.kind.label().to_string(),
        title: p.title.clone(),
        why: p.why.clone(),
        asked: p.asked.clone(),
        state,
        who: p.who,
        may_approve: may_approve(state, p.who, role),
        writes: p
            .writes
            .iter()
            .map(|w| {
                let a = console_write::action(&w.action);
                WriteView {
                    action: w.action.clone(),
                    title: a.map_or_else(|| w.action.clone(), |a| a.title.to_string()),
                    target: w.target.clone(),
                    change: shown_change(a, &w.change),
                }
            })
            .collect(),
        inputs: inputs(&p.writes),
        checks: p.checks.clone(),
        steps: p.steps.clone(),
        waits,
        outcome: r.outcome.as_ref().map_or(Value::Null, |o| {
            json!({
                "status": o.status.name(), "summary": o.summary, "error": o.error,
                "finished_ms": o.finished_ms,
            })
        }),
        created_ms: r.created_ms,
        expires_ms: r.expires_ms,
    }
}

/// When card `r` ended, if it has at `now_ms`: its apply's end, else its decision, else its
/// expiry.
pub fn ended_ms(r: &Record, now_ms: i64) -> Option<i64> {
    if let Some(o) = &r.outcome {
        return o.finished_ms;
    }
    match r.state {
        Stage::Pending | Stage::Approved if !approval::is_stale(r, now_ms) => None,
        Stage::Pending | Stage::Approved | Stage::Expired => Some(r.expires_ms),
        Stage::Denied | Stage::Used => r.decided_ms.or(r.used_ms).or(Some(r.expires_ms)),
    }
}

/// Card `r` as a reader with `access` sees it at `now_ms`, `known` holding the cards it may
/// wait for; `None` when the reader has no role on its space, or it is not a card.
pub fn view_of(r: &Record, known: &[Record], access: &Access, now_ms: i64) -> Option<View> {
    let p = payload_of(r)?;
    let role = access.role(&p.space)?;
    let shallow = |id: &str| {
        known
            .iter()
            .find(|w| w.id == id)
            .and_then(|w| Some((w, payload_of(w)?)))
            .map(|(w, wp)| (wp.title.clone(), state(w, &wp, &|_| false, now_ms)))
    };
    let done = |id: &str| shallow(id).is_some_and(|(_, s)| s == State::Done);
    let waits = p
        .waits
        .iter()
        .map(|id| {
            let (title, state) =
                shallow(id).unwrap_or_else(|| ("A card that is gone".into(), State::Expired));
            Wait {
                id: id.clone(),
                title,
                state,
            }
        })
        .collect();
    let s = state(r, &p, &done, now_ms);
    Some(view(r, &p, s, Some(role), waits))
}

/// The views of `cards` that `access` may see (viewer or above on their space), open or ended
/// within [`ENDED_SHOWN_MS`] of `now_ms`, newest first. `known` holds the other cards they may
/// wait for.
pub fn views(cards: &[Record], known: &[Record], access: &Access, now_ms: i64) -> Vec<View> {
    let all: Vec<Record> = known.iter().chain(cards).cloned().collect();
    let mut out: Vec<View> = cards
        .iter()
        .filter(|r| ended_ms(r, now_ms).is_none_or(|t| now_ms.saturating_sub(t) < ENDED_SHOWN_MS))
        .filter_map(|r| view_of(r, &all, access, now_ms))
        .collect();
    out.sort_by(|a, b| (b.created_ms, &b.id).cmp(&(a.created_ms, &a.id)));
    out
}

/// The changes a card's writes are made with at approval, from `values` (`card-approve`'s,
/// `{"<write index>": {value}}`, or at `begin` `{digest}`): a secret's must have the SHA-256 the
/// card was checked with; every other write's is the one kept.
pub fn approved_changes(p: &Payload, values: &Value) -> std::result::Result<Vec<Value>, String> {
    let values = match values {
        Value::Null => Map::new(),
        Value::Object(o) => o.clone(),
        _ => return Err("`values` is an object by write index.".into()),
    };
    let secret = |i: usize| {
        p.writes.get(i).is_some_and(|w| {
            console_write::action(&w.action).is_some_and(|a| needs_secret(a, &w.target))
        })
    };
    if let Some(k) = values
        .keys()
        .find(|k| k.parse::<usize>().ok().is_none_or(|i| !secret(i)))
    {
        return Err(format!(
            "Write `{k}` takes no value: only a secret's value is sent at approval."
        ));
    }
    p.writes
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if !secret(i) {
                return Ok(w.change.clone());
            }
            let n = i + 1;
            let given = values
                .get(&i.to_string())
                .ok_or_else(|| format!("Type the value for write {n} again to approve it."))?;
            if console_write::secret_digest(given) != w.change["digest"] {
                return Err(format!(
                    "The value for write {n} is not the one this card was checked with: check \
                     the card again with it, then approve."
                ));
            }
            Ok(given.clone())
        })
        .collect()
}

/// The Proton Mail write consumes a staged .eml export, which needs no mailbox credential.
pub fn needs_secret(a: &Action, target: &Value) -> bool {
    a.change == Change::Secret
        && !(a.id == console_write::MAIL_BACKFILL_START && target["provider"] == "proton")
}

/// The checks a `write_probe` answered (`{checks}`), each id made unique within the card
/// against `seen`; an answer with none readable is one failed check.
pub fn probed(answer: Result<Value>, seen: &mut Vec<String>) -> Vec<Check> {
    let checks: Vec<Check> = match answer {
        Err(e) => vec![Check::new("check", "Check", Status::Fail, e.to_string())],
        Ok(v) => serde_json::from_value(v["checks"].clone())
            .ok()
            .filter(|c: &Vec<Check>| !c.is_empty())
            .unwrap_or_else(|| {
                vec![Check::new(
                    "check",
                    "Check",
                    Status::Fail,
                    "The check answered nothing readable; check the card again.",
                )]
            }),
    };
    checks
        .into_iter()
        .map(|mut c| {
            let mut id = c.id.clone();
            let mut n = 2;
            while seen.contains(&id) {
                id = format!("{}-{n}", c.id);
                n += 1;
            }
            seen.push(id.clone());
            c.id = id;
            c
        })
        .collect()
}

/// One line saying what a card's apply came to: each write's own message (never a revealed
/// value: a write answers that in `reveal`, which is left out), or where it stopped.
pub fn apply_summary(titles: &[&str], made: &[Value], failed: Option<&str>) -> String {
    let mut parts: Vec<String> = made
        .iter()
        .zip(titles)
        .map(|(m, t)| match m["message"].as_str() {
            Some(msg) if !msg.is_empty() => format!("{t}: {msg}"),
            _ => format!("{t}: done."),
        })
        .collect();
    if let Some(why) = failed {
        let t = titles.get(made.len()).copied().unwrap_or("A write");
        parts.push(format!(
            "{t} failed: {why} ({} of {} writes were made.)",
            made.len(),
            titles.len()
        ));
    }
    approval::line(&parts.join(" "))
}

/// What a card's outcome keeps of what its writes answered: each write's action and message
/// only, never a value it revealed.
pub fn kept_answer(actions: &[&str], made: &[Value]) -> Value {
    let writes: Vec<Value> = made
        .iter()
        .zip(actions)
        .map(|(m, a)| json!({ "action": a, "message": m["message"].as_str() }))
        .collect();
    json!({ "writes": writes })
}

/// What `approval.create` does with a new card for `key` asked by `caller`, given the `open`
/// cards: answers the one already open for the same request, whoever asked it (Change… twice
/// opens one card); refuses a caller with [`MAX_OPEN_PER_CALLER`] open already; else `None`, a
/// new card is made.
pub fn open_for<'a>(
    open: &'a [Record],
    key: Option<&str>,
    caller: &str,
) -> std::result::Result<Option<&'a Record>, String> {
    let open: Vec<&Record> = open
        .iter()
        .filter(|r| r.kind.name() == KIND && r.state == Stage::Pending)
        .collect();
    if let Some(r) = key.and_then(|k| open.iter().find(|r| r.summary[REQUEST].as_str() == Some(k)))
    {
        return Ok(Some(r));
    }
    let mine = open.iter().filter(|r| r.caller_id == caller).count();
    if mine >= MAX_OPEN_PER_CALLER {
        return Err(format!(
            "{mine} cards you proposed are still open: discard or decide one, then propose again."
        ));
    }
    Ok(None)
}

/// Why `approval.card_update` does not replace record `r`'s payload, read with digest `was`:
/// it is not a card, it is no longer pending, or it changed since.
pub fn update_refusal(r: &Record, was: &str) -> Option<String> {
    let id = &r.id;
    if r.kind.name() != KIND {
        Some(format!("{id} is not a card."))
    } else if r.state != Stage::Pending {
        Some(format!(
            "Card {id} is {}, so it no longer changes.",
            r.state.name()
        ))
    } else if r.digest != was {
        Some(format!(
            "Card {id} changed meanwhile: read it again, then make your change."
        ))
    } else {
        None
    }
}

/// Selects the cards the Directory keeps that are open, or could have ended at or after the
/// time bound to each `?`; [`views`] narrows them by when they ended. Every approval record is
/// kept as JSON.
pub const CARDS_SQL: &str = "SELECT record FROM approvals WHERE json_extract(record, '$.kind') = 'card' AND (state IN ('pending', 'approved') OR expires_ms >= ? OR json_extract(record, '$.decided_ms') >= ?) ORDER BY expires_ms DESC LIMIT 500";

/// Selects every pending card: `approval.create` answers the one open for the same request
/// (whoever asked) and counts the caller's own against [`MAX_OPEN_PER_CALLER`].
pub const OPEN_CARDS_SQL: &str = "SELECT record FROM approvals WHERE json_extract(record, '$.kind') = 'card' AND state = 'pending'";
