//! The console's one write path: `/console/write/{action}/begin` and `/finish`, each with a body
//! of `{target, change}`. `begin` checks both, answers the exact change in words and a passkey
//! challenge whose purpose is bound to the caller, the action, the target and the change's
//! digest; `finish` takes the same body with the passkey's answer, works the purpose out again
//! from what it is sent now (so a changed body finds no challenge), and makes the write once.
//! The Directory keeps each challenge for [`CHALLENGE_TTL_MS`] and gives it out once
//! ([`redeem`]).
//!
//! [`ACTIONS`] is the one table of writes: each action's handler (the capability that makes it,
//! or the tool `dispatch` runs for it under the same policy gate as MCP), the policy its passkey
//! answers, whether it is destructive, and how its target and change are read and summarised.
//! The pure parts are here; [`begin`] and [`finish`] do the rest. A write is always bound to one
//! person: the one signed in to the console, or the one an app acts for when the action allows
//! a bearer ([`Action::by_bearer`]); only that person's passkey answers it.
//!
//! [`CHALLENGE_TTL_MS`]: pigeon_core::webauthn::CHALLENGE_TTL_MS

use pigeon_core::approval::canonical;
use pigeon_core::oauth::hash;
use serde::Serialize;
use serde_json::{Map, Value, json};
use worker::{Error, Result};

use crate::Context;
use crate::cards::Kind as CardKind;
use crate::passkeys::Passkeys;
use crate::users::{Caller, User};

/// What makes an approved write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    /// The hosted capability of this name, through its `write_check` and `write_make`.
    Capability(&'static str),
    /// This tool, run by `dispatch` for the person, through the same policy gate as MCP.
    Tool(&'static str),
}

/// What the person's passkey answers for a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// The person's own passkey, bound to the exact change.
    Passkey,
    /// As [`Policy::Passkey`], and to the digest of the approval being decided, so the passkey
    /// covers the exact call or plan the approval holds.
    Approval,
    /// The person's `call_tool` policy for the tool first: a call it refuses is refused before
    /// the passkey, and one it gates on the passkey is approved with this one, once.
    ToolGate,
}

/// What a write's target is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// An id: 1 to 200 base64url characters.
    Id,
    /// An instance's id: 1 to 64 of A-Z, a-z, 0-9, `-`, `_` and `.`, with at most one `/`,
    /// such as `incumbent-a`, `owner/name` or the home instance's `pigeon.dev`. The record's own
    /// validation (`instances::record::check_id`) still decides what a saved id may be.
    Instance,
    /// The approved DigitalOcean configuration: `{instance, team_id, version}`.
    DigitalOceanTeam,
    /// A named Data Ingest connection and its current generation.
    IngestConnection,
    IngestCompute,
    /// A compute key to store and register at once: `{instance, name, version, generation}`,
    /// the generation being the compute key's active one (or null), with no fingerprint yet.
    IngestComputeStore,
    /// An account's historical mailbox, scoped to a space and a supported provider.
    MailBackfill,
    /// A page of retained raw mail with failed parsing, scoped to its space.
    MailReparse,
    SharedSitesAdmission,
    SharedSitesConversion,
    SharedSitesIncumbentReview,
    SharedSitesZoneOwnership,
    /// A person's name, as an invite takes it.
    Name,
    /// `on` or `off`.
    Switch,
    /// A secret's name: 1 to 128 of A-Z, a-z, 0-9, `_` and `-`.
    Secret,
    /// A proxy credential's label.
    Label,
    /// A proxy credential's id.
    Token,
    /// A site's selection: `{instance, site, host}`.
    Site,
    /// This one fixed word, or nothing.
    Fixed(&'static str),
}

/// What a write's change is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing: null or `{}`.
    Nothing,
    /// `{value}`, or at `begin` only `{digest}`: the value's base64url SHA-256, so the value is
    /// sent once. Bound by its digest.
    Secret,
    /// The exact fingerprint of the current Droplet health check plan.
    DropletHealthPlan,
    /// The exact ID of a waiting Droplet health check.
    DropletHealthJob,
    /// `{record}`: an instance record as JSON text, bound by its digest.
    Record,
    /// `{days}`: a proxy credential's lifetime.
    Days,
    /// `{name}`: a site visitor's name.
    Visitor,
    /// `{user}`: a site visitor's user id.
    VisitorUser,
    /// `{release}`: an immutable site release.
    Release,
    /// `{rev}`: a commit or branch, `main` when not given.
    Rev,
    /// `{set}`: model defaults by slot.
    Models,
    /// Concurrency caps for AI agents.
    Caps,
    /// `{text}`: a note to a run.
    Note,
    /// The amounts a run is extended by.
    Extend,
    /// `{admin}`: true to make a person an admin, false a member.
    Admin,
    /// `{person, role}`: a person's id and their role on the target instance, `owner`,
    /// `operator`, `viewer` or `none` to remove them.
    Member,
    /// `{members}`: 1 to [`MAX_MEMBERS`] ids of the grants an app's dialog listed
    /// (`crate::delegates`), sorted, so the passkey covers exactly those.
    Members,
    /// `{continue, connection, only?, size_bytes?, max_live_bytes?}`: the plan the timeline asks
    /// for after a run (docs/plans/jobs-unified.md): a continuation, or a pick-up of the files a
    /// run skipped as too large (`only: too_large`) or failed (`only: failed`).
    IngestPlan,
    /// `{values?}`: an approval card's secrets by the index of their write, each `{value}`, or at
    /// `begin` only `{digest}`, as [`Change::Secret`]. Bound by their digests.
    CardValues,
}

/// The most writes an approval card holds, and so the most values `card-approve` takes.
pub const MAX_CARD_WRITES: usize = 8;

pub const MAIL_BACKFILL_START: &str = "data-mail-backfill-start";
pub const MAIL_REPARSE: &str = "data-mail-reparse";

/// The most grants one app's disconnect names.
pub const MAX_MEMBERS: usize = 100;

/// One write the console makes.
#[derive(Debug, PartialEq, Eq)]
pub struct Action {
    /// The id in its path, such as `secret-set`.
    pub id: &'static str,
    /// What it does, in a few words, for the confirm dialog.
    pub title: &'static str,
    pub handler: Handler,
    pub policy: Policy,
    /// Whether it removes or revokes something, or moves something live back: the dialog's
    /// button is a danger one.
    pub destructive: bool,
    /// Whether an app acting for the person (the iOS app, by bearer) may make it; the passkey
    /// is still the person's.
    pub by_bearer: bool,
    pub target: Target,
    pub change: Change,
    /// The kind of approval card it is made through (docs/plans/console-approvals-home.md,
    /// A1), and so who approves it by default; `None` for a one-click action (A7), which keeps
    /// its own `begin` and `finish`.
    pub card: Option<CardKind>,
}

const fn act(
    id: &'static str,
    title: &'static str,
    handler: Handler,
    destructive: bool,
    target: Target,
    change: Change,
) -> Action {
    let policy = match handler {
        Handler::Tool(_) => Policy::ToolGate,
        Handler::Capability(_) => Policy::Passkey,
    };
    Action {
        id,
        title,
        handler,
        policy,
        destructive,
        by_bearer: false,
        target,
        change,
        card: None,
    }
}

/// `a`, made through an approval card of `kind` (A1): its web `begin` and `finish` answer 410.
const fn card(kind: CardKind, a: Action) -> Action {
    Action {
        card: Some(kind),
        ..a
    }
}

/// `a`, which the app may also make by bearer for the person it acts for: the same purpose,
/// policy gate and passkey as from the console; only how the person is found differs.
const fn app(a: Action) -> Action {
    Action {
        by_bearer: true,
        ..a
    }
}

use Handler::{Capability as Cap, Tool};

/// Every write the console makes. Those in [`app`] are also every write the iOS app makes
/// (docs/plans/console-redesign.md, "Bearer parity"); `land-approval` and the two Apple
/// signing writes are not in the app, so they stay the console's own.
pub const ACTIONS: &[Action] = &[
    card(
        CardKind::Plan,
        act(
            crate::instances::tenancy::ADMIT,
            "Admit a shared Sites tenant",
            Cap("instances"),
            false,
            Target::SharedSitesAdmission,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Plan,
        act(
            crate::instances::tenancy::conversion::ACTION,
            "Convert an existing account to shared Sites",
            Cap("instances"),
            false,
            Target::SharedSitesConversion,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Plan,
        act(
            crate::instances::tenancy::conversion::REVIEW_ACTION,
            "Review incumbent changes",
            Cap("instances"),
            false,
            Target::SharedSitesIncumbentReview,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Record,
        act(
            crate::instances::tenancy::zone::ACTION,
            "Reserve a zone for a shared Sites tenant",
            Cap("instances"),
            false,
            Target::SharedSitesZoneOwnership,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Credential,
        app(act(
            "secret-set",
            "Set a secret",
            Cap("secrets"),
            false,
            Target::Secret,
            Change::Secret,
        )),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::scaleway_compute::SET,
            "Register a Scaleway compute credential",
            Cap(crate::ingest::NAME),
            false,
            Target::IngestCompute,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::digitalocean_compute::SET,
            "Register a DigitalOcean compute credential",
            Cap(crate::ingest::NAME),
            false,
            Target::IngestCompute,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::scaleway_compute::STORE,
            "Store and register a Scaleway compute credential",
            Cap(crate::ingest::NAME),
            false,
            Target::IngestComputeStore,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::digitalocean_compute::STORE,
            "Store and register a DigitalOcean compute credential",
            Cap(crate::ingest::NAME),
            false,
            Target::IngestComputeStore,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::connections::SET_KEY,
            "Set a bucket connection credential",
            Cap(crate::ingest::NAME),
            false,
            Target::IngestConnection,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            MAIL_BACKFILL_START,
            "Start a historical mailbox import",
            Cap("console"),
            false,
            Target::MailBackfill,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Ingest,
        act(
            MAIL_REPARSE,
            "Reparse retained email",
            Cap("console"),
            false,
            Target::MailReparse,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::multipart::SET_KEY,
            "Check and store an R2 key for large-file uploads",
            Cap(crate::ingest::NAME),
            false,
            Target::Instance,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::backup_key::SET_KEY,
            "Check and store the Data backup's B2 key",
            Cap(crate::ingest::NAME),
            false,
            Target::Instance,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::ingest::backup_key::SET_EXPORT_KEY,
            "Check and store the Data export's B2 key",
            Cap(crate::ingest::NAME),
            false,
            Target::Instance,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::digitalocean::SET_TOKEN,
            "Set a DigitalOcean token",
            Cap(crate::digitalocean::NAME),
            false,
            Target::DigitalOceanTeam,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::digitalocean::spaces::SET_KEY,
            "Set a DigitalOcean Spaces key",
            Cap(crate::digitalocean::NAME),
            false,
            Target::DigitalOceanTeam,
            Change::Secret,
        ),
    ),
    card(
        CardKind::Credential,
        act(
            crate::digitalocean::health::SET_TOKEN,
            "Set a Droplet provisioning token",
            Cap(crate::digitalocean::NAME),
            false,
            Target::DigitalOceanTeam,
            Change::Secret,
        ),
    ),
    act(
        crate::digitalocean::health::START,
        "Run a temporary Droplet health check",
        Cap(crate::digitalocean::NAME),
        false,
        Target::DigitalOceanTeam,
        Change::DropletHealthPlan,
    ),
    act(
        crate::digitalocean::health::CANCEL,
        "Cancel this Droplet health check",
        Cap(crate::digitalocean::NAME),
        true,
        Target::DigitalOceanTeam,
        Change::DropletHealthJob,
    ),
    card(
        CardKind::Access,
        app(act(
            "token-issue",
            "Issue a proxy token",
            Cap("proxy"),
            false,
            Target::Label,
            Change::Days,
        )),
    ),
    card(
        CardKind::Access,
        app(act(
            "token-revoke",
            "Revoke a proxy token",
            Cap("proxy"),
            true,
            Target::Token,
            Change::Nothing,
        )),
    ),
    card(
        CardKind::Link,
        app(act(
            "linked-unlink",
            "Unlink a Cloudflare account",
            Cap("linked"),
            true,
            Target::Instance,
            Change::Nothing,
        )),
    ),
    // Relink through a card (docs/plans/console-approvals-home.md, "Relink through a card"):
    // `linked` checks the pending link the OAuth return sealed, and swaps it in.
    card(
        CardKind::Link,
        act(
            crate::linked::RELINK,
            "Relink a Cloudflare account",
            Cap("linked"),
            false,
            Target::Instance,
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Record,
        app(act(
            "instance-put",
            "Save an instance record",
            Cap("instances"),
            false,
            Target::Instance,
            Change::Record,
        )),
    ),
    card(
        CardKind::Access,
        app(act(
            "visitor-invite",
            "Invite a site visitor",
            Cap("console"),
            false,
            Target::Site,
            Change::Visitor,
        )),
    ),
    card(
        CardKind::Access,
        app(act(
            "visitor-revoke",
            "Remove a site visitor",
            Cap("console"),
            true,
            Target::Site,
            Change::VisitorUser,
        )),
    ),
    card(
        CardKind::Access,
        app(act(
            "passkey-remove",
            "Remove a passkey",
            Cap("users"),
            true,
            Target::Id,
            Change::Nothing,
        )),
    ),
    card(
        CardKind::Access,
        app(act(
            "app-disconnect",
            "Disconnect an app",
            Cap("users"),
            true,
            Target::Id,
            Change::Nothing,
        )),
    ),
    // Console only: every client of one app for one person, as Access › People lists them. The
    // target is any one of them; the change lists all the dialog showed.
    card(
        CardKind::Access,
        act(
            "app-group-disconnect",
            "Disconnect an app",
            Cap("users"),
            true,
            Target::Id,
            Change::Members,
        ),
    ),
    card(
        CardKind::Access,
        app(act(
            "invite",
            "Invite a person",
            Cap("users"),
            false,
            Target::Name,
            Change::Nothing,
        )),
    ),
    // Console only: the iOS app does not make admins.
    card(
        CardKind::Access,
        act(
            "person-admin",
            "Change whether a person is an admin",
            Cap("users"),
            false,
            Target::Id,
            Change::Admin,
        ),
    ),
    // Console only, as making admins is: who belongs to an instance (docs/plans/membership.md).
    card(
        CardKind::Access,
        act(
            "member-set",
            "Change a person's role on an instance",
            Cap("users"),
            false,
            Target::Instance,
            Change::Member,
        ),
    ),
    // Console only, as making admins is: removing a person and all that is theirs. `begin`
    // answers what goes (`users::removal_lines`); the rules are asked again at `finish`.
    card(
        CardKind::Access,
        act(
            "user-remove",
            "Remove a person",
            Cap("users"),
            true,
            Target::Id,
            Change::Nothing,
        ),
    ),
    app(act(
        "land-approve",
        "Approve a landing",
        Cap("console"),
        false,
        Target::Id,
        Change::Nothing,
    )),
    card(
        CardKind::Setting,
        act(
            "land-approval",
            "Set whether landings wait for approval",
            Cap("console"),
            false,
            Target::Switch,
            Change::Nothing,
        ),
    ),
    app(Action {
        policy: Policy::Approval,
        ..act(
            "approval-approve",
            "Approve a request",
            Cap("console"),
            false,
            Target::Id,
            Change::Nothing,
        )
    }),
    app(act(
        "approval-deny",
        "Deny a request",
        Cap("console"),
        false,
        Target::Id,
        Change::Nothing,
    )),
    // Console only: the person revokes a delegation they granted
    // (docs/plans/approval-delegation.md). Its own passkey, not a card; the agent can never make
    // it, and the app does not draw delegations.
    act(
        "grant-revoke",
        "Revoke a delegation",
        Cap("console"),
        true,
        Target::Id,
        Change::Nothing,
    ),
    // An approval card's one passkey (A4): bound to the card's digest, which covers its writes
    // (a secret by its SHA-256) and its checks; the writes are made in this request (A11).
    app(Action {
        policy: Policy::Approval,
        ..act(
            "card-approve",
            "Approve a card",
            Cap("console"),
            false,
            Target::Id,
            Change::CardValues,
        )
    }),
    // Apple signing (P8): shown in Access › Secrets once APPLE_ASC_KEY is set.
    card(
        CardKind::Setting,
        act(
            "apple-adopt",
            "Adopt the app's bundle id",
            Cap("apple"),
            false,
            Target::Fixed(pigeon_core::apple::BUNDLE_ID),
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Setting,
        act(
            "apple-identity",
            "Create the app's signing identity",
            Cap("apple"),
            false,
            Target::Fixed(pigeon_core::apple::BUNDLE_ID),
            Change::Nothing,
        ),
    ),
    card(
        CardKind::Setting,
        app(act(
            "model-defaults",
            "Set model defaults",
            Tool("ai_agents_models"),
            false,
            Target::Fixed("models"),
            Change::Models,
        )),
    ),
    card(
        CardKind::Setting,
        app(act(
            "agents-config",
            "Set AI agent limits",
            Tool("ai_agents_config"),
            false,
            Target::Fixed("limits"),
            Change::Caps,
        )),
    ),
    app(act(
        "site-rollback",
        "Roll a site back to a release",
        Tool("site_rollback"),
        true,
        Target::Instance,
        Change::Release,
    )),
    app(act(
        "site-deploy",
        "Deploy a site",
        Tool("site_deploy"),
        false,
        Target::Instance,
        Change::Rev,
    )),
    // The timeline: plan what follows an ingest run. The plan only asks for the person's passkey
    // approval (Needs you); nothing runs from here (docs/plans/jobs-unified.md).
    card(
        CardKind::Ingest,
        act(
            "data-ingest-plan",
            "Plan what follows an ingest run",
            Tool("data_ingest_plan"),
            false,
            Target::Instance,
            Change::IngestPlan,
        ),
    ),
    app(act(
        "run-stop",
        "Stop a run",
        Tool("ai_agents_stop"),
        true,
        Target::Id,
        Change::Nothing,
    )),
    app(act(
        "run-note",
        "Send a run a note",
        Tool("ai_agents_note"),
        false,
        Target::Id,
        Change::Note,
    )),
    app(act(
        "run-extend",
        "Extend a run's budget",
        Tool("ai_agents_extend"),
        false,
        Target::Id,
        Change::Extend,
    )),
    // The timeline's landing card (docs/plans/console-timeline.md): cancel a landing, through
    // the same policy gate as MCP's `land_cancel`.
    app(act(
        "land-cancel",
        "Cancel a landing",
        Tool("land_cancel"),
        true,
        Target::Id,
        Change::Nothing,
    )),
];

/// The action named `id`.
pub fn action(id: &str) -> Option<&'static Action> {
    ACTIONS.iter().find(|a| a.id == id)
}

/// What the web's `begin` or `finish` of `action` answers instead of making it, by 410, when
/// `action` is made through an approval card (phase 5); `None` for a one-click action, and for
/// an app by bearer, which keeps its own until it draws cards.
pub fn gone_for_web(action: &Action, by_bearer: bool) -> Option<String> {
    (action.card.is_some() && !by_bearer).then(|| {
        format!(
            "{} is made through a card on Home now: use Change… to propose it, then check it and \
             approve it there with your passkey.",
            action.title
        )
    })
}

/// A write's two steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Begin,
    Finish,
}

/// The action and step a `/console/write/{action}/{begin|finish}` path names.
pub fn route(path: &str) -> Option<(&'static Action, Step)> {
    let (id, step) = path.strip_prefix("/console/write/")?.split_once('/')?; // route: session
    let step = match step {
        "begin" => Step::Begin,
        "finish" => Step::Finish,
        _ => return None,
    };
    Some((action(id)?, step))
}

/// The slots model defaults may be set in.
pub const MODEL_SLOTS: &[&str] = &[
    "planner",
    "executor",
    "mechanical",
    "summary",
    "planner_integrate",
    "planner_docs",
    "planner_fix",
    "planner_design",
];

/// The concurrency caps AI agents may be given.
pub const CAPS: &[&str] = &[
    "max_live_runs",
    "max_executors_per_planner",
    "executor_reserve",
];

/// The amounts a run may be extended by.
pub const EXTEND: &[&str] = &["cost_usd", "turns", "wall_min", "sandbox_min", "executors"];

pub fn id_like(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An instance's id as a write may name it (see [`Target::Instance`]).
pub fn instance_like(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.matches('/').count() <= 1
        && !s.starts_with(['/', '.'])
        && !s.ends_with(['/', '.'])
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn digest_like(s: &str) -> bool {
    s.len() == 43 && id_like(s)
}

/// A secret's change, checked, at `step`: `{value}`, trimmed and not empty; or at `begin` only
/// `{digest}`, the value's base64url SHA-256, so the value is sent once.
fn secret(raw: &Value, step: Step) -> std::result::Result<Value, String> {
    let o = object(raw)?;
    only(&o, &["value", "digest"], true)?;
    let s = |k: &str| o.get(k).and_then(Value::as_str);
    Ok(match (s("value").map(str::trim), s("digest"), step) {
        (Some(""), ..) => return Err("the value is empty".into()),
        (Some(v), None, _) => json!({ "value": v }),
        (None, Some(d), Step::Begin) if digest_like(d) => json!({ "digest": d }),
        (None, Some(_), Step::Begin) => return Err("not a SHA-256 digest".into()),
        _ => return Err("the change is {value}, or {digest} to begin".into()),
    })
}

/// The digest a checked secret change is bound by: its value's base64url SHA-256 (the form
/// [`pigeon_core::oauth::hash`] answers), or the digest it was sent as.
pub fn secret_digest(change: &Value) -> Value {
    match change["value"].as_str() {
        Some(v) => json!(hash(v)),
        None => change["digest"].clone(),
    }
}

/// `v` as an object, null or `{}` as an empty one.
fn object(v: &Value) -> std::result::Result<Map<String, Value>, String> {
    match v {
        Value::Null => Ok(Map::new()),
        Value::Object(o) => Ok(o.clone()),
        _ => Err("the change must be an object".into()),
    }
}

/// An object with only `keys`, at least one of them when `some`.
fn only(o: &Map<String, Value>, keys: &[&str], some: bool) -> std::result::Result<(), String> {
    if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(format!("the change has no field `{k}`"));
    }
    if some && o.is_empty() {
        return Err(format!("the change sets none of {}", keys.join(", ")));
    }
    Ok(())
}

impl Action {
    /// `raw` as this action's target: a trimmed string, or for a site its selection.
    pub fn target(&self, raw: &Value) -> std::result::Result<Value, String> {
        let text = || raw.as_str().map(str::trim).unwrap_or_default();
        Ok(match self.target {
            Target::Id => {
                let t = text();
                if !id_like(t) {
                    return Err("the target is not an id".into());
                }
                json!(t)
            }
            Target::Instance => {
                let t = text();
                if !instance_like(t) {
                    return Err("the target is not an instance's id".into());
                }
                json!(t)
            }
            Target::SharedSitesAdmission => {
                let object = raw
                    .as_object()
                    .ok_or("select a reviewed shared Sites admission")?;
                only(
                    object,
                    &["instance", "account", "version", "revision", "linked_ms"],
                    true,
                )?;
                let instance = raw["instance"]
                    .as_str()
                    .filter(|id| instance_like(id))
                    .ok_or("select an instance")?;
                let account = raw["account"]
                    .as_str()
                    .filter(|id| {
                        id.len() == 32
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                    .ok_or("select a Cloudflare account")?;
                let version = raw["version"]
                    .as_u64()
                    .ok_or("the instance record version is missing")?;
                let revision = raw["revision"]
                    .as_u64()
                    .ok_or("the account revision is missing")?;
                let linked_ms = raw["linked_ms"]
                    .as_i64()
                    .filter(|time| *time > 0)
                    .ok_or("the OAuth link version is missing")?;
                json!({"instance":instance,"account":account,"version":version,"revision":revision,"linked_ms":linked_ms})
            }
            Target::SharedSitesConversion => {
                use crate::instances::tenancy::conversion::Target;
                let target: Target = serde_json::from_value(raw.clone())
                    .map_err(|_| "Select a reviewed shared Sites conversion.")?;
                if !instance_like(&target.instance) || !target.valid() {
                    return Err("The shared Sites conversion review is invalid.".into());
                }
                json!(target)
            }
            Target::SharedSitesIncumbentReview => {
                use crate::instances::tenancy::conversion::ReviewTarget;
                let target: ReviewTarget = serde_json::from_value(raw.clone())
                    .map_err(|_| "Select reviewed incumbent changes.")?;
                if !instance_like(&target.ownership.instance) || !target.ownership.valid() {
                    return Err("The incumbent re-review is invalid.".into());
                }
                json!(target)
            }
            Target::SharedSitesZoneOwnership => {
                use crate::instances::tenancy::zone::Target;
                let target: Target = serde_json::from_value(raw.clone())
                    .map_err(|_| "Select a reviewed tenant zone.")?;
                if !instance_like(&target.instance) || !target.valid() {
                    return Err("The tenant zone ownership review is invalid.".into());
                }
                json!(target)
            }
            Target::DigitalOceanTeam => {
                let o = raw
                    .as_object()
                    .ok_or("the target is {instance, team_id, version}")?;
                only(o, &["instance", "team_id", "version"], true)?;
                let instance = raw["instance"]
                    .as_str()
                    .filter(|id| instance_like(id))
                    .ok_or("the target must name an instance")?;
                let team = raw["team_id"]
                    .as_str()
                    .filter(|id| pigeon_cloud::compute::is_digitalocean_team_id(id))
                    .ok_or("the target must name a valid DigitalOcean team")?;
                let version = raw["version"]
                    .as_u64()
                    .ok_or("the target needs the approved record version")?;
                json!({"instance": instance, "team_id": team, "version": version})
            }
            Target::MailReparse => {
                let o = raw.as_object().ok_or("expected a mail reparse target")?;
                only(o, &["instance", "after"], true)?;
                let instance = raw["instance"]
                    .as_str()
                    .filter(|id| instance_like(id))
                    .ok_or("expected an instance ID")?;
                let after = optional_mail_field(raw, "after", 64)?;
                if after.is_some_and(|id| !pigeon_ingest::mail_backfill::valid_reparse_cursor(id)) {
                    return Err("expected a cursor from a mail reparse result".into());
                }
                json!({"instance": instance, "after": after})
            }
            Target::MailBackfill => {
                let o = raw
                    .as_object()
                    .ok_or("expected a historical mailbox target")?;
                only(
                    o,
                    &[
                        "instance",
                        "account",
                        "provider",
                        "export_prefix",
                        "dry_run",
                    ],
                    true,
                )?;
                let instance = raw["instance"]
                    .as_str()
                    .filter(|id| instance_like(id))
                    .ok_or("expected an instance ID")?;
                let account = optional_mail_field(raw, "account", 254)?;
                let provider = optional_mail_field(raw, "provider", 20)?;
                use pigeon_ingest::mail_backfill as wire;
                if account.is_some_and(|a| !wire::valid_account(a)) {
                    return Err("enter the mailbox username".into());
                }
                if provider.is_some_and(|p| !wire::PROVIDERS.contains(&p)) {
                    return Err("choose Gmail, iCloud Mail, Fastmail, or Proton Mail".into());
                }
                let prefix = optional_mail_field(raw, "export_prefix", 150)?;
                if prefix.is_some_and(|p| wire::export_id(p).is_none()) {
                    return Err(
                        "expected a Proton export prefix such as mail-exports/example/".into(),
                    );
                }
                let dry_run = match &raw["dry_run"] {
                    Value::Bool(on) => *on,
                    Value::Null => false,
                    _ => return Err("dry_run must be true or false".into()),
                };
                json!({"instance": instance, "account": account, "provider": provider, "export_prefix": prefix, "dry_run": dry_run})
            }
            Target::IngestConnection | Target::IngestCompute | Target::IngestComputeStore => {
                let object = raw
                    .as_object()
                    .ok_or("expected a bucket connection target")?;
                let compute = self.target == Target::IngestCompute;
                if compute {
                    only(
                        object,
                        &["instance", "name", "version", "generation", "fingerprint"],
                        true,
                    )?;
                } else {
                    only(object, &["instance", "name", "version", "generation"], true)?;
                }
                let instance = raw["instance"]
                    .as_str()
                    .filter(|id| instance_like(id))
                    .ok_or("expected an instance ID")?;
                let name = raw["name"]
                    .as_str()
                    .filter(|name| crate::ingest::connections::valid_name(name))
                    .ok_or("expected a bucket connection name")?;
                let version = raw["version"]
                    .as_u64()
                    .ok_or("expected the approved record version")?;
                let generation = match &raw["generation"] {
                    Value::Null => None,
                    value => Some(
                        value
                            .as_str()
                            .filter(|id| {
                                if matches!(
                                    self.target,
                                    Target::IngestCompute | Target::IngestComputeStore
                                ) {
                                    crate::ingest::scaleway_compute::valid_generation(id)
                                } else {
                                    crate::ingest::connections::valid_generation(id)
                                }
                            })
                            .ok_or("invalid credential generation")?,
                    ),
                };
                let mut target = json!({"instance": instance, "name": name, "version": version, "generation": generation});
                if compute {
                    let fingerprint = raw["fingerprint"]
                        .as_str()
                        .filter(|value| digest_like(value))
                        .ok_or("invalid Secrets Store metadata fingerprint")?;
                    target["fingerprint"] = json!(fingerprint);
                }
                target
            }
            Target::Name => json!(crate::users::invite_name(text())?),
            Target::Switch => match text() {
                t @ ("on" | "off") => json!(t),
                _ => return Err("the target is on or off".into()),
            },
            Target::Secret => {
                let t = text();
                if t.is_empty() || t.len() > 128 || !id_like(t) {
                    return Err("the target is not a secret's name".into());
                }
                json!(t)
            }
            Target::Label => json!(crate::proxy::label(text())?),
            Target::Token => json!(crate::proxy::id(text())?),
            Target::Site => {
                let o = raw
                    .as_object()
                    .ok_or("the target is {instance, site, host}")?;
                only(o, &["instance", "site", "host", "segment"], false)?;
                let field = |k: &str| {
                    o.get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && s.len() <= 253)
                        .map(str::to_string)
                        .ok_or_else(|| format!("the target needs `{k}`"))
                };
                let mut target = json!({ "instance": field("instance")?, "site": field("site")?, "host": field("host")? });
                if let Some(segment) = o.get("segment") {
                    let segment = segment
                        .as_str()
                        .filter(|segment| crate::instances::record::label(segment))
                        .ok_or("invalid mount segment")?;
                    target["segment"] = json!(segment);
                }
                target
            }
            Target::Fixed(word) => match raw {
                Value::Null => json!(word),
                v if v.as_str().map(str::trim) == Some(word) => json!(word),
                _ => return Err(format!("the target is `{word}`")),
            },
        })
    }

    /// `raw` as this action's change, checked, at `step`. A secret's value is required at
    /// `finish`; at `begin` its digest stands for it.
    pub fn change(&self, raw: &Value, step: Step) -> std::result::Result<Value, String> {
        let o = object(raw)?;
        let s = |k: &str| o.get(k).and_then(Value::as_str);
        Ok(match self.change {
            Change::Nothing => {
                only(&o, &[], false)?;
                json!({})
            }
            Change::Secret => secret(raw, step)?,
            Change::DropletHealthJob => {
                only(&o, &["run"], true)?;
                let run = s("run")
                    .filter(|id| {
                        id.len() == 32
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    })
                    .ok_or("expected the exact Droplet health job ID")?;
                json!({"run":run})
            }
            Change::DropletHealthPlan => {
                only(&o, &["plan"], true)?;
                let plan = s("plan")
                    .filter(|value| digest_like(value))
                    .ok_or("expected the current Droplet health plan fingerprint")?;
                json!({"plan":plan})
            }
            Change::Record => {
                only(&o, &["record", "digest", "jobs_audit"], true)?;
                let record = s("record").ok_or("the change is {record}")?;
                if s("digest").is_some_and(|d| d != hash(record)) {
                    return Err("the digest is not the record's".into());
                }
                if let Some(action) = o.get("jobs_audit") {
                    if !matches!(action.as_str(), Some("create" | "reuse")) {
                        return Err("the Jobs audit action must be create or reuse".into());
                    }
                    json!({ "record": record, "jobs_audit": action })
                } else {
                    json!({ "record": record })
                }
            }
            Change::Days => {
                only(&o, &["days"], false)?;
                let days = crate::proxy::days(o.get("days").unwrap_or(&Value::Null))?;
                json!({ "days": days })
            }
            Change::Visitor => {
                only(&o, &["name"], true)?;
                json!({ "name": crate::users::invite_name(s("name").unwrap_or_default())? })
            }
            Change::VisitorUser => {
                only(&o, &["user"], true)?;
                match s("user").map(str::trim) {
                    Some(u) if id_like(u) => json!({ "user": u }),
                    _ => return Err("the change is {user}, a visitor's id".into()),
                }
            }
            Change::Release => {
                only(&o, &["release"], true)?;
                match s("release").map(str::trim) {
                    Some(r) if pigeon_core::site_publish::is_release_id(r) => {
                        json!({ "release": r })
                    }
                    _ => return Err("the change is {release}, a site release id".into()),
                }
            }
            Change::Rev => {
                only(&o, &["rev"], false)?;
                let rev = s("rev").map(str::trim).unwrap_or("main");
                let ok = (1..=200).contains(&rev.len())
                    && rev
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
                if !ok {
                    return Err("the rev is a commit or branch".into());
                }
                json!({ "rev": rev })
            }
            Change::Models => {
                only(&o, &["set"], true)?;
                let set = o
                    .get("set")
                    .and_then(Value::as_object)
                    .ok_or("the change is {set}")?;
                only(set, MODEL_SLOTS, true)?;
                for (slot, model) in set {
                    let m = model.as_str().map(str::trim).unwrap_or_default();
                    if m.is_empty() || m.len() > 100 || m.chars().any(char::is_control) {
                        return Err(format!("`{slot}` is not a model"));
                    }
                }
                json!({ "set": set })
            }
            Change::Caps => {
                only(&o, CAPS, true)?;
                if o.values().any(|v| v.as_u64().is_none_or(|n| n > 64)) {
                    return Err("each limit is a whole number up to 64".into());
                }
                Value::Object(o)
            }
            Change::Note => {
                only(&o, &["text"], true)?;
                match s("text") {
                    Some(t) if !t.trim().is_empty() && t.len() <= 4000 => json!({ "text": t }),
                    _ => return Err("the note is 1 to 4000 characters".into()),
                }
            }
            Change::Admin => {
                only(&o, &["admin"], true)?;
                match o.get("admin") {
                    Some(Value::Bool(b)) => json!({ "admin": b }),
                    _ => return Err("the change is {admin}, true or false".into()),
                }
            }
            Change::Member => {
                only(&o, &["person", "role"], true)?;
                let person = s("person").map(str::trim).unwrap_or_default();
                if !id_like(person) {
                    return Err("the change's person is not an id".into());
                }
                let role = s("role").unwrap_or_default().trim();
                crate::membership::parse_setting(role)?;
                json!({ "person": person, "role": role })
            }
            Change::Members => {
                only(&o, &["members"], true)?;
                let list = o
                    .get("members")
                    .and_then(Value::as_array)
                    .ok_or("the change is {members}, a list of ids")?;
                let mut ids: Vec<&str> = Vec::new();
                for m in list {
                    match m.as_str().map(str::trim) {
                        Some(id) if id_like(id) => ids.push(id),
                        _ => return Err("each member is an id".into()),
                    }
                }
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() || ids.len() > MAX_MEMBERS {
                    return Err(format!("the change lists 1 to {MAX_MEMBERS} members"));
                }
                json!({ "members": ids })
            }
            Change::IngestPlan => {
                only(
                    &o,
                    &[
                        "continue",
                        "connection",
                        "only",
                        "size_bytes",
                        "max_live_bytes",
                    ],
                    true,
                )?;
                let run = s("continue")
                    .filter(|r| pigeon_ingest::container_job::valid_run(r))
                    .ok_or("the change names the run to follow, `continue`")?;
                let connection = s("connection")
                    .filter(|n| crate::ingest::connections::valid_name(n))
                    .ok_or("the change names the run's bucket connection")?;
                let mut out = json!({ "continue": run, "connection": connection });
                match o.get("only") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(w)) if w == "too_large" || w == "failed" => {
                        out["only"] = json!(w);
                    }
                    Some(_) => return Err("`only` is too_large or failed".into()),
                }
                for k in ["size_bytes", "max_live_bytes"] {
                    match o.get(k) {
                        None | Some(Value::Null) => {}
                        Some(v) => {
                            let n = v
                                .as_u64()
                                .filter(|n| *n > 0)
                                .ok_or_else(|| format!("`{k}` is a number of bytes"))?;
                            out[k] = json!(n);
                        }
                    }
                }
                out
            }
            Change::CardValues => {
                only(&o, &["values"], false)?;
                let values = match o.get("values") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(v)) => v.clone(),
                    Some(_) => return Err("`values` is an object by write index".into()),
                };
                let mut out = Map::new();
                for (k, v) in values {
                    let index = k
                        .parse::<usize>()
                        .ok()
                        .filter(|i| *i < MAX_CARD_WRITES && i.to_string() == k)
                        .ok_or("each value is keyed by its write's index")?;
                    out.insert(index.to_string(), secret(&v, step)?);
                }
                json!({ "values": out })
            }
            Change::Extend => {
                only(&o, EXTEND, true)?;
                let ok = o.iter().all(|(k, v)| {
                    if k == "cost_usd" {
                        v.as_f64().is_some_and(|n| n > 0.0)
                    } else {
                        v.as_u64().is_some_and(|n| n > 0)
                    }
                });
                if !ok {
                    return Err("each amount is more than 0".into());
                }
                Value::Object(o)
            }
        })
    }

    /// What the passkey is bound to of a checked `change`: the change itself, but a secret's
    /// value and a record by their digest.
    pub fn bound(&self, change: &Value) -> Value {
        match self.change {
            Change::CardValues => {
                let values: Map<String, Value> = change["values"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| (k.clone(), json!({ "digest": secret_digest(v) })))
                    .collect();
                json!({ "values": values })
            }
            Change::Secret => json!({ "digest": secret_digest(change) }),
            Change::Record => {
                let mut bound = json!({ "digest": hash(change["record"].as_str().unwrap_or("")) });
                if let Some(action) = change.get("jobs_audit") {
                    bound["jobs_audit"] = action.clone();
                }
                bound
            }
            _ => change.clone(),
        }
    }

    /// The tool's arguments for a tool write of checked `target` and `change`.
    pub fn args(&self, target: &Value, change: &Value) -> Value {
        let mut args = match change {
            Value::Object(o) => o.clone(),
            _ => Map::new(),
        };
        match self.handler {
            Handler::Tool("site_rollback" | "site_deploy" | "data_ingest_plan") => {
                args.insert("instance".into(), target.clone());
            }
            Handler::Tool("ai_agents_stop" | "ai_agents_note" | "ai_agents_extend") => {
                args.insert("run".into(), target.clone());
            }
            Handler::Tool("land_cancel") => {
                args.insert("id".into(), target.clone());
            }
            _ => {}
        }
        Value::Object(args)
    }

    /// The change in words, for the confirm dialog: never a secret's value.
    pub fn summary(&self, target: &Value, bound: &Value) -> Summary {
        let target_text = match target {
            Value::String(s) => s.clone(),
            v if matches!(
                self.target,
                Target::IngestConnection | Target::IngestCompute | Target::IngestComputeStore
            ) =>
            {
                format!(
                    "{} / {} (record version {})",
                    v["instance"].as_str().unwrap_or(""),
                    v["name"].as_str().unwrap_or(""),
                    v["version"],
                )
            }
            v if self.target == Target::SharedSitesConversion => format!(
                "{} / Cloudflare account {} (record version {})",
                v["instance"].as_str().unwrap_or(""),
                v["account"].as_str().unwrap_or(""),
                v["version"],
            ),
            v if self.target == Target::SharedSitesIncumbentReview => format!(
                "{} / Cloudflare account {} (record version {}, inventory revision {})",
                v["ownership"]["instance"].as_str().unwrap_or(""),
                v["ownership"]["account"].as_str().unwrap_or(""),
                v["ownership"]["version"],
                v["revision"],
            ),
            v if self.target == Target::SharedSitesZoneOwnership => format!(
                "{} / {} / Cloudflare account {} (record version {}, inventory revision {})",
                v["instance"].as_str().unwrap_or(""),
                v["zone"].as_str().unwrap_or(""),
                v["account"].as_str().unwrap_or(""),
                v["version"],
                v["revision"],
            ),
            v if self.target == Target::DigitalOceanTeam => format!(
                "{} / DigitalOcean team {} (record version {})",
                v["instance"].as_str().unwrap_or(""),
                v["team_id"].as_str().unwrap_or(""),
                v["version"],
            ),
            v => format!(
                "{} / {} ({})",
                v["instance"].as_str().unwrap_or(""),
                v["site"].as_str().unwrap_or(""),
                v["host"].as_str().unwrap_or("")
            ),
        };
        let change = match self.change {
            Change::Secret => vec![format!(
                "new value, SHA-256 {}",
                bound["digest"].as_str().unwrap_or("")
            )],
            Change::Record => vec![format!(
                "new record, SHA-256 {}",
                bound["digest"].as_str().unwrap_or("")
            )],
            Change::Models => bound["set"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or("")))
                .collect(),
            _ => bound
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| match v {
                    Value::String(s) => format!("{k}: {s}"),
                    v => format!("{k}: {v}"),
                })
                .collect(),
        };
        Summary {
            action: self.id,
            title: self.title,
            target: target_text,
            change,
            destructive: self.destructive,
        }
    }
}

/// What the confirm dialog shows before the passkey.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub action: &'static str,
    pub title: &'static str,
    pub target: String,
    pub change: Vec<String>,
    pub destructive: bool,
}

/// The digest a write's passkey is bound to: the caller's id, the action, the target, the
/// bound change, and for [`Policy::Approval`] the approval's own purpose.
pub fn digest(
    action: &Action,
    caller: &str,
    target: &Value,
    bound: &Value,
    anchor: Option<&str>,
) -> String {
    hash(&canonical(&json!({
        "action": action.id,
        "caller": caller,
        "target": target,
        "change": bound,
        "anchor": anchor,
    })))
}

/// The challenge purpose for a write with `digest`.
pub fn purpose(action: &Action, digest: &str) -> String {
    format!("console:write:{}:{digest}", action.id)
}

/// A challenge as the Directory keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub purpose: String,
    pub challenge: String,
    pub expires_ms: i64,
}

/// Takes the stored challenge for `purpose` at `now_ms`: it is gone after, whether it was
/// answered or not, so it is used once. One past its time, or for another purpose, is refused.
pub fn redeem(
    stored: &mut Option<Stored>,
    purpose: &str,
    now_ms: i64,
) -> std::result::Result<String, &'static str> {
    const GONE: &str = "this challenge is used or has expired";
    match stored.take() {
        Some(s) if s.expires_ms > now_ms && s.purpose == purpose => Ok(s.challenge),
        _ => Err(GONE),
    }
}

// ---- the steps ----

/// A checked write, as its handler gets it.
pub struct Write<'a> {
    pub action: &'static Action,
    pub target: Value,
    pub change: Value,
    /// The person making it, whose passkey answers it.
    pub person: &'a User,
}

impl Write<'_> {
    /// The target as text, for an action whose target is one.
    pub fn text(&self) -> &str {
        self.target.as_str().unwrap_or_default()
    }
}

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// The hosted capability that makes `action`'s writes.
fn owner<'a>(cx: &'a Context<'a>, name: &str) -> Result<&'a dyn crate::Capability> {
    cx.hosted
        .capabilities
        .iter()
        .find(|c| c.name() == name)
        .map(|c| c.as_ref())
        .ok_or_else(|| {
            bad(format!(
                "`{name}` is not hosted here, so it makes no writes"
            ))
        })
}

/// `raw` as `action`'s change for checked `target`, at `step`, with what the platform binds to it
/// now: for `linked-unlink`, the digest of the link it removes.
pub async fn checked_change(
    cx: &Context<'_>,
    action: &'static Action,
    target: &Value,
    raw: &Value,
    step: Step,
) -> Result<Value> {
    let mut change = action.change(raw, step).map_err(bad)?;
    if action.id == "linked-unlink" {
        let instance = target.as_str().unwrap_or_default();
        change["link_digest"] = json!(crate::linked::unlink_digest(cx.env, instance).await?);
    }
    Ok(change)
}

/// Refuses a write its person may not make: [`crate::membership::check_write`], except for
/// `card-approve`, which needs operator or above on the card's space here (a viewer never
/// approves) and its kind's role at `finish` ([`crate::cards::approve`]).
pub async fn check_person(cx: &Context<'_>, w: &Write<'_>) -> Result<()> {
    if w.action.id == crate::cards::APPROVE {
        return crate::cards::check_approver(cx.env, w.person, w.text()).await;
    }
    crate::membership::check_write(cx.env, w).await
}

/// Probes a write for an approval card (`Capability::write_probe`): its checks. A tool's write is
/// asked of the person's policy only, as `begin` asks it.
pub async fn probe(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    match w.action.handler {
        Handler::Capability(name) => owner(cx, name)?.write_probe(cx, w).await,
        Handler::Tool("data_ingest_plan")
            if crate::approvals::refused(&w.person.name, "data_ingest_plan").is_none() =>
        {
            ingest_plan_checks(cx, w).await
        }
        Handler::Tool(tool) => {
            let check = match crate::approvals::refused(&w.person.name, tool) {
                Some(why) => crate::cards::Check::new(
                    "policy",
                    "Policy",
                    crate::cards::Status::Fail,
                    format!("{why}."),
                ),
                None => crate::cards::Check::new(
                    "policy",
                    "Policy",
                    crate::cards::Status::Ok,
                    format!(
                        "Your policy lets `{tool}` run; it runs once, as you, when the card is approved."
                    ),
                ),
            };
            Ok(json!({ "checks": [check] }))
        }
    }
}

fn optional_mail_field<'a>(
    target: &'a Value,
    name: &str,
    limit: usize,
) -> std::result::Result<Option<&'a str>, String> {
    let value = &target[name];
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .map(str::trim)
        .filter(|text| {
            !text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
        })
        .map(Some)
        .ok_or_else(|| format!("invalid mailbox {name}"))
}

fn mail_backfill_target(target: &Value) -> Result<(&str, &str, &str, Option<&str>)> {
    let instance = target["instance"]
        .as_str()
        .ok_or_else(|| bad("expected an instance"))?;
    let provider = target["provider"]
        .as_str()
        .ok_or_else(|| bad("choose the email provider"))?;
    let account = target["account"]
        .as_str()
        .ok_or_else(|| bad("enter the mailbox username"))?;
    let prefix = target["export_prefix"].as_str();
    if (provider == "proton") != prefix.is_some() {
        return Err(bad(
            "a Proton Mail import requires a staged export; only Proton Mail uses this prefix",
        ));
    }
    Ok((instance, provider, account, prefix))
}

pub(super) async fn probe_mail_backfill(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let (instance, provider, account, prefix) = mail_backfill_target(&w.target)?;
    if !pigeon_ingest::mail_backfill::valid_input(
        provider,
        account,
        w.change["value"].as_str(),
        prefix,
    ) {
        return Err(bad("Check the mailbox username and provider credential."));
    }
    crate::mail_backfill::probe(cx, instance).await
}

pub async fn start_mail_backfill(cx: &Context<'_>, w: &Write<'_>, approval: &str) -> Result<Value> {
    let (instance, provider, account, prefix) = mail_backfill_target(&w.target)?;
    let password = w.change["value"].as_str();
    let dry_run = w.target["dry_run"] == true;
    let data = crate::mail_backfill::start(
        cx,
        crate::mail_backfill::Start {
            instance,
            provider,
            account,
            password,
            export_prefix: prefix,
            approval,
            dry_run,
        },
    )
    .await?;
    let mode = if dry_run {
        "Historical mailbox dry run"
    } else {
        "Historical mailbox import"
    };
    let message = data["run"].as_str().map_or_else(
        || format!("{mode} queued."),
        |run| format!("{mode} queued as {run}."),
    );
    Ok(json!({"message": message, "data": data}))
}

/// An ingest plan's checks for its card: the person's policy (asked before this is called), then
/// its bucket connection and large-file uploads ([`crate::ingest::plan_checks`]).
async fn ingest_plan_checks(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let mut checks = vec![crate::cards::Check::new(
        "policy",
        "Policy",
        crate::cards::Status::Ok,
        "Your policy lets `data_ingest_plan` run; it runs once, as you, when the card is approved.",
    )];
    checks.extend(
        crate::ingest::plan_checks(cx.env, w.text(), w.change["connection"].as_str()).await?,
    );
    Ok(crate::ingest::probe::answer(checks))
}

/// Makes an approved write `w`, once: by its capability's `write_make`, or by its tool through
/// `dispatch` for the person, under the same policy gate as MCP. Both `finish` and an approval
/// card's apply make writes here.
pub async fn make(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let (action, person) = (w.action, w.person);
    match action.handler {
        Handler::Capability(name) => owner(cx, name)?.write_make(cx, w).await,
        Handler::Tool(tool) => {
            let mut args = action.args(&w.target, &w.change);
            if let Some(id) = crate::approvals::approve_own(cx.env, person, tool, &args).await? {
                args[crate::approvals::ARG] = json!(id);
            }
            // A plan is made for the person who asked, who approves it with their passkey.
            let caller = Caller {
                user: person.clone(),
                acting_for: (tool == "data_ingest_plan").then(|| person.clone()),
                run: None,
            };
            let person_cx = Context {
                account: cx.account,
                env: cx.env,
                hosted: cx.hosted,
                caller: Some(&caller),
                caller_note: None,
                instance: None,
                worker: cx.worker,
            };
            let data = crate::dispatch(&person_cx, tool, &args).await?;
            Ok(json!({ "message": format!("{}: done.", action.title), "data": data }))
        }
    }
}

/// The checked target and change, and the purpose bound to them for `who`.
async fn bind(
    cx: &Context<'_>,
    action: &'static Action,
    person: &User,
    target: &Value,
    change: &Value,
    step: Step,
) -> Result<(Value, Value, Value, String)> {
    let target = action.target(target).map_err(bad)?;
    let change = checked_change(cx, action, &target, change, step).await?;
    let bound = action.bound(&change);
    let anchor = match action.policy {
        Policy::Approval => {
            Some(crate::approvals::purpose(cx.env, target.as_str().unwrap_or("")).await?)
        }
        _ => None,
    };
    let d = digest(action, &person.id, &target, &bound, anchor.as_deref());
    Ok((target, change, bound, d))
}

/// Starts `action` for `person`: checks the target and change, asks its handler, and answers the
/// change's summary and a passkey challenge bound to it. A handler's `errors` are answered as
/// they are, with no challenge.
pub async fn begin(
    cx: &Context<'_>,
    passkeys: &Passkeys,
    action: &'static Action,
    person: &User,
    target: &Value,
    change: &Value,
) -> Result<Value> {
    let (target, change, bound, d) = bind(cx, action, person, target, change, Step::Begin).await?;
    let w = Write {
        action,
        target: target.clone(),
        change,
        person,
    };
    // The person's role on the instance the write is about (docs/plans/membership.md).
    check_person(cx, &w).await?;
    let checked = match action.handler {
        Handler::Capability(name) => owner(cx, name)?.write_check(cx, &w).await?,
        Handler::Tool(tool) => {
            if let Some(why) = crate::approvals::refused(&person.name, tool) {
                return Err(bad(why));
            }
            Value::Null
        }
    };
    if checked.get("errors").is_some() {
        return Ok(checked);
    }
    let mut out = passkeys
        .sign_in_begin(cx.env, &purpose(action, &d), Some(person.id.as_str()))
        .await?;
    let mut summary = crate::to_value(action.summary(&target, &bound));
    if let Value::Object(more) = checked {
        for (k, v) in more {
            summary[&k] = v.clone();
            out[&k] = v;
        }
    }
    out["summary"] = summary;
    out["digest"] = json!(d);
    Ok(out)
}

/// Finishes `action` for `person`: the passkey's answer in `body` must be theirs, to the
/// challenge bound to this exact target and change; then the write is made, once.
#[allow(clippy::too_many_arguments)]
pub async fn finish(
    cx: &Context<'_>,
    passkeys: &Passkeys,
    action: &'static Action,
    person: &User,
    target: &Value,
    change: &Value,
    body: &Value,
) -> Result<Value> {
    let (target, change, _, d) = bind(cx, action, person, target, change, Step::Finish).await?;
    passkeys
        .sign_in_finish(cx.env, &purpose(action, &d), body, Some(person.id.as_str()))
        .await?;
    let w = Write {
        action,
        target,
        change,
        person,
    };
    // Asked again, now: a role taken away since `begin` holds.
    check_person(cx, &w).await?;
    make(cx, &w).await
}
