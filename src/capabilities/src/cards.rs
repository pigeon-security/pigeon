//! Approval cards (docs/plans/console-approvals-home.md): every console change that is not a
//! one-click action is proposed as a card, checked on the server, approved once with the
//! person's passkey, then made by the existing `write_make` of each write it holds.
//!
//! This module holds the contract the server, the console and the smoke suite share: a card's
//! stored payload ([`Payload`]), what reads answer ([`View`]), and one check ([`Check`]). The
//! console fixtures `console/web/fixtures/card.*.json` are recorded [`View`]s, and the smoke
//! suite checks them against these types. Change both together.
//!
//! Phase 0 lands the types and the probe default; the store, routes and runner come in phase 1.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::Result;

/// The approval kind a card is stored as (`pigeon_core::approval::Kind::Other`).
pub const KIND: &str = "card";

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
    /// Where in the write's change the value goes, dotted: `value`, `tools`, `set.planner`.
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
