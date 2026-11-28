//! Capability options (docs/plans/capability-options.md): what each capability lets a person set
//! for an instance, declared once next to its tools, and drawn by the console's eight primitives
//! (`views/options.js`) and the iOS app with no per-capability client code.
//!
//! Each capability module exports one `pub const OPTIONS: Options`; [`DECLARED`] lists them by
//! capability name, the way `write::ACTIONS` lists writes. A capability with no line has nothing
//! to set: its drawer shows the four sections empty, and Disable.
//!
//! Two reads answer a declaration resolved for one instance (built by the resolver beside this
//! module, never here: this module is pure, no I/O, like `sections.rs`):
//!
//! - `capability_options {instance, capability}` answers a [`Drawer`]: each setting's value and
//!   choices, each credential's [`State`] from its [`Probe`], each check, and every write ready
//!   to send as `{action, target, change}` ([`Write`]). The console passes those to its
//!   ConfirmDialog unchanged; `begin` checks them again as it always has.
//! - `capabilities_options {instance}` answers a [`List`]: each capability's row (summary,
//!   attention, what it needs, what Disable also removes).
//!
//! Validation: [`problems`] checks each declared pattern, `max` and required setting of the
//! capabilities a record has on, then each declaration's cross-field [`Options::rules`];
//! `record::validate` calls it beside `catalogue::problems`. A [`Problem`] names the setting
//! path it is about, so a refusal lands on that field in the drawer and in an agent's
//! `instance_propose` answer.
//!
//! Secrets never cross: a drawer answers credential states, never values.
//!
//! THE CONTRACT. The JSON below is fixed by this file's `Serialize` derives; the console
//! fixtures `console/web/fixtures/capability_options.<capability>.json` are recorded answers of
//! it and the smoke test checks them against these types. Change both together.

use serde::Serialize;
use serde_json::Value;

use crate::instances::record::Instance;

// ---------------------------------------------------------------------------------------------
// The declaration: what a capability module writes.
// ---------------------------------------------------------------------------------------------

/// Every declaration, by capability name. Phase 1 lands it empty; each capability's phase adds
/// its line here and its `OPTIONS` in its own module.
pub const DECLARED: &[(&str, &Options)] = &[];

/// The declaration for `capability`, if it has one.
pub fn declared(capability: &str) -> Option<&'static Options> {
    DECLARED
        .iter()
        .find(|(name, _)| *name == capability)
        .map(|(_, o)| *o)
}

/// What one capability lets a person set. Serialized (without `rules`) as the declaration a
/// remote Worker sends in its `CapabilityManifest.options`.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Options {
    /// How the capability is on for an instance.
    pub on: On,
    /// What Disable does, in one sentence, for the Danger zone: "Removes the redirects; the
    /// hosts stop answering." Empty: the generic sentence.
    pub effect: &'static str,
    /// The list row's Options column, from the resolved values, joined with " · ".
    pub summary: &'static [Summary],
    pub settings: &'static [Setting],
    pub connections: &'static [Connection],
    pub checks: &'static [Check],
    /// Rules across several fields, in Rust: each answers the problems it finds on a record
    /// that has this capability on. Not serialized.
    #[serde(skip)]
    pub rules: &'static [Rule],
}

/// A cross-field rule.
pub type Rule = fn(&Instance) -> Vec<Problem>;

impl Options {
    /// Nothing declared yet: on by its catalogue entry, nothing to set.
    pub const EMPTY: Options = Options {
        on: On::Entry,
        effect: "",
        summary: &[],
        settings: &[],
        connections: &[],
        checks: &[],
        rules: &[],
    };
}

/// How a capability is on for an instance.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum On {
    /// Its field holds `{state: "enabled"}` (publishing, source, ci, observability).
    State,
    /// Its catalogue entry is in the record (`capabilities.<name>` or at its `field`).
    Entry,
    /// Its field is a non-empty list or map (redirects; site.passkeys).
    NonEmpty,
}

/// One part of the list row's summary.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Summary {
    /// The value at `path`, when set.
    Value { path: &'static str },
    /// Each row at `path` drawn by `show`, `{column}` replaced: "{host} → {to}". At most three,
    /// then "+N more".
    Rows {
        path: &'static str,
        show: &'static str,
    },
    /// "3 bucket connections": the number of items at `path`.
    Count {
        path: &'static str,
        noun: &'static str,
    },
}

/// A value in the record, at `path` under the capability's own field (`team_id`,
/// `spaces.region`, `forward.to`; `""` for the field itself).
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Setting {
    pub path: &'static str,
    pub label: &'static str,
    /// One line under the field. For a text with a pattern, what a valid value looks like.
    pub hint: &'static str,
    #[serde(flatten)]
    pub kind: Kind,
    /// Required settings must be set while the capability is on ([`problems`]).
    pub optional: bool,
    /// Shown, and checked, only while the setting at this path (same capability) has a value.
    pub shown_if: Option<&'static str>,
}

/// What a setting is. Serialized flat into the setting with `"kind": "<name>"`.
#[derive(Serialize, Clone, Copy, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    Text {
        mono: bool,
        pattern: Option<Pattern>,
        /// The longest value, in characters; 0 for no limit.
        max: u16,
    },
    /// A select (more than four choices) or a segmented control.
    Choice { choices: Choices },
    /// `false` is written as absent, as the record does.
    Toggle,
    /// Comma-separated in the field; an array in the record.
    List {
        mono: bool,
        pattern: Option<Pattern>,
        max: u16,
    },
    /// A list of rows (redirects), or a map keyed by the `key` column (site.passkeys).
    Rows {
        key: &'static str,
        map: bool,
        max: u16,
        columns: &'static [Setting],
    },
    /// The capability's placement: choices from `catalogue::linked_placements`.
    Placement,
}

/// A value's shape: `regex` for the clients to hint as one types (JavaScript syntax, anchored),
/// `check` for the platform to enforce. Both describe the same rule; the platform's is the one
/// that counts.
#[derive(Serialize, Clone, Copy)]
pub struct Pattern {
    pub regex: &'static str,
    #[serde(skip)]
    pub check: fn(&str) -> bool,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pattern")
            .field("regex", &self.regex)
            .finish()
    }
}

/// Where a choice's options come from.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Choices {
    /// `(value, label)` pairs.
    Fixed(&'static [(&'static str, &'static str)]),
    /// Resolved on the server for this instance.
    From(Source),
}

/// A list the server resolves for a choice.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The record's sites, by name.
    Sites,
    /// The record's zones.
    Zones,
    /// The instance's members (`app_federation_people`).
    Members,
    /// Peer instances (`instances_list`, without this one).
    Instances,
    /// The read tools federation may share (`federation::READS`).
    FederationTools,
    /// Jobs' audit bucket: "create a new one" or an existing bucket (`app_jobs_audit_plan`).
    JobsAuditBuckets,
}

/// A connection the capability needs.
#[derive(Serialize, Clone, Copy, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Connection {
    Credential(Credential),
    /// Items in the record at `path` (`connections` under data.ingest), each with the item's own
    /// settings (Edit source) and credentials.
    Collection {
        id: &'static str,
        path: &'static str,
        noun: &'static str,
        /// The item's own settings, at paths under the item.
        item: &'static [Setting],
        credentials: &'static [Credential],
    },
}

/// A credential: set through an existing write, its state read through an existing read.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Credential {
    pub id: &'static str,
    pub label: &'static str,
    /// What it may do, for the row and the Set dialog: "account:read".
    pub scope: &'static str,
    pub input: Input,
    pub shown_if: Option<&'static str>,
    /// The read that says how it stands, and how its answer maps to a state.
    pub status: Probe,
    /// The `write::ACTIONS` id that sets it, such as `digitalocean-token-set`.
    pub set: &'static str,
    /// A read (in `ops.rs` READS, taking `instance`) that checks it works, if there is one.
    pub verify: Option<&'static str>,
}

/// How a credential's value is typed.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Input {
    Single,
    /// Two parts joined by `sep`: `KEY_ID:SECRET`.
    Pair {
        sep: &'static str,
        first: &'static str,
        second: &'static str,
    },
}

/// A read that says how a credential stands.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// A read in `ops.rs` READS taking `instance`, such as `digitalocean_status`.
    pub tool: &'static str,
    /// Where the state word is in its answer, dotted: `state`, `credential`. For a collection's
    /// credential, relative to the item's entry in the answer (found by the item's key).
    pub at: &'static str,
    /// Each state word and what it means. A word not listed reads as `Missing`.
    pub states: &'static [(&'static str, State)],
}

/// How a credential stands.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(tag = "state", content = "action", rename_all = "snake_case")]
pub enum State {
    Missing,
    Saved,
    Verified,
    /// Something to do, said for the row: "Scope changed. Replace the key."
    NeedsAction(&'static str),
}

/// A check the drawer offers.
#[derive(Serialize, Clone, Copy, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    /// A read-only check: the row shows its answer.
    Read {
        id: &'static str,
        label: &'static str,
        tool: &'static str,
    },
    /// Plan → approve with passkey → follow → cancel (the Droplet runner check).
    Planned {
        id: &'static str,
        label: &'static str,
        /// The read that answers the plan and the last run.
        status: &'static str,
        start: &'static str,
        cancel: Option<&'static str>,
        /// `(label, dotted path in the status answer)`.
        facts: &'static [(&'static str, &'static str)],
    },
}

/// A problem with a record, naming the setting it is about.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub capability: String,
    /// The setting's path under the capability's field (`""` for the field itself; a rows
    /// setting's row as `<path>.<index>.<column>`).
    pub path: String,
    pub message: String,
}

// Constructors, for short declarations.

pub const fn text(path: &'static str, label: &'static str, hint: &'static str) -> Setting {
    Setting {
        path,
        label,
        hint,
        kind: Kind::Text {
            mono: false,
            pattern: None,
            max: 0,
        },
        optional: false,
        shown_if: None,
    }
}

pub const fn mono(path: &'static str, label: &'static str, pattern: Pattern) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Text {
            mono: true,
            pattern: Some(pattern),
            max: 0,
        },
        optional: false,
        shown_if: None,
    }
}

pub const fn optional_mono(path: &'static str, label: &'static str, pattern: Pattern) -> Setting {
    Setting {
        optional: true,
        ..mono(path, label, pattern)
    }
}

pub const fn toggle(path: &'static str, label: &'static str) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Toggle,
        optional: true,
        shown_if: None,
    }
}

pub const fn choice(
    path: &'static str,
    label: &'static str,
    choices: &'static [(&'static str, &'static str)],
) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Choice {
            choices: Choices::Fixed(choices),
        },
        optional: false,
        shown_if: None,
    }
}

pub const fn hint(s: Setting, hint: &'static str) -> Setting {
    Setting { hint, ..s }
}

pub const fn shown_if(s: Setting, path: &'static str) -> Setting {
    Setting {
        shown_if: Some(path),
        ..s
    }
}

// ---------------------------------------------------------------------------------------------
// The answers: what the two reads return. The resolver builds them; clients only draw them.
// ---------------------------------------------------------------------------------------------

/// A write ready to send to `/console/write/<action>/{begin,finish}` as `{target, change}`.
/// For a credential's `set`, `change` is null: the client puts the typed value there
/// (`{digest}` at begin, `{value}` at finish), exactly as `confirm({prepare})` does.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Write {
    pub action: String,
    /// The action's title, for the dialog.
    pub title: String,
    pub destructive: bool,
    pub target: Value,
    pub change: Value,
}

/// A read ready to run through `/app/op`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Read {
    pub op: String,
    pub args: Value,
}

/// The pill on a row or drawer header.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Attention {
    /// `warn` or `danger`.
    pub tone: String,
    pub text: String,
}

/// `capability_options {instance, capability}`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Drawer {
    pub instance: String,
    pub capability: String,
    /// The catalogue's title for it (its name when it has none).
    pub title: String,
    pub about: String,
    /// Whether a declaration exists (false: the four sections are empty).
    pub declared: bool,
    pub on: bool,
    /// Whether the record cannot be changed here (home's platform capabilities).
    pub read_only: bool,
    /// The record's version the answer was resolved from: an `instance-put` must name it.
    pub version: u64,
    /// Where the capability's settings sit in the record, dotted: `cloud.digitalocean`,
    /// `network.redirects`, `capabilities.secrets`. A setting's record path is
    /// `<field>.<path>`.
    pub field: String,
    /// `(label, value)` facts for the header: placement, Worker, version.
    pub facts: Vec<(String, String)>,
    pub attention: Option<Attention>,
    pub settings: Vec<SettingAnswer>,
    pub connections: Vec<ConnectionAnswer>,
    pub checks: Vec<CheckAnswer>,
    pub danger: Danger,
    /// The record's problems on this capability's paths, as validation finds them now.
    pub problems: Vec<Problem>,
    /// How a settings change is saved: `instance-put` for this instance, with `change: null`
    /// (the client puts `{record}` there). Null when `read_only`.
    pub save: Option<Write>,
    /// Every op and action name this answer uses, so the shell can allow exactly these beside
    /// its static lists.
    pub reads: Vec<String>,
    pub writes: Vec<String>,
}

/// A setting with its value and, for a choice, its options resolved.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SettingAnswer {
    pub path: String,
    /// `<field>.<path>`, dotted, as the client edits the record.
    pub record_path: String,
    pub label: String,
    pub hint: String,
    /// `text`, `choice`, `toggle`, `list`, `rows` or `placement`.
    pub kind: String,
    pub mono: bool,
    /// JavaScript regex source, anchored; null for none.
    pub pattern: Option<String>,
    pub max: u16,
    pub optional: bool,
    pub shown_if: Option<String>,
    /// Whether `shown_if` holds now.
    pub shown: bool,
    /// The current value in the record: a string, bool, array or, for `rows`, an array of row
    /// objects (a map's key as its `key` column); null when unset.
    pub value: Value,
    /// For `choice` and `placement`: the options, each `{value, label}` and, where choosing it
    /// adds to the `instance-put` change (Jobs' audit bucket), `change`.
    pub choices: Vec<ChoiceAnswer>,
    /// For `rows`: the key column, whether a map, and the columns (each a `SettingAnswer` whose
    /// `path` is the column and whose `value` is null).
    pub key: Option<String>,
    pub map: bool,
    pub columns: Vec<SettingAnswer>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ChoiceAnswer {
    /// The choice as the clients compare and show it.
    pub value: String,
    pub label: String,
    /// The choice as the record stores it, which the client writes: `301` (a number) for a
    /// redirect's status; null to write the setting as absent (the record's default).
    pub json: Value,
    /// Merged into the `instance-put` change when this is chosen: `{"jobs_audit": "create"}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Value>,
}

/// A credential or a collection, resolved.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionAnswer {
    Credential(Box<CredentialAnswer>),
    Collection {
        id: String,
        path: String,
        record_path: String,
        noun: String,
        /// The item's settings, values null, for Add.
        item: Vec<SettingAnswer>,
        items: Vec<ItemAnswer>,
    },
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct CredentialAnswer {
    pub id: String,
    pub label: String,
    pub scope: String,
    pub input: Input,
    /// Whether `shown_if` holds now.
    pub shown: bool,
    /// `missing`, `saved`, `verified` or `needs_action`.
    pub state: String,
    /// What to do, for `needs_action`; else null.
    pub action: Option<String>,
    /// When it expires (`credentials_expiry`), ms since the epoch; null when unknown.
    pub expires_ms: Option<u64>,
    /// The write that sets it, target resolved, change null. Null when it cannot be set yet
    /// (`why` says what is first).
    pub set: Option<Write>,
    pub verify: Option<Read>,
    pub why: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ItemAnswer {
    /// The item's key in the collection (a connection's name).
    pub key: String,
    /// `(label, value)` facts: provider, bucket, region.
    pub facts: Vec<(String, String)>,
    /// The item's values, by setting path, for Edit source.
    pub values: Value,
    pub credentials: Vec<CredentialAnswer>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckAnswer {
    /// The client runs `read` and shows its answer.
    Read {
        id: String,
        label: String,
        read: Read,
    },
    Planned(Box<PlannedAnswer>),
}

/// A planned check, resolved (boxed in [`CheckAnswer`]; serialized flat beside its `kind`).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct PlannedAnswer {
    pub id: String,
    pub label: String,
    /// `unavailable` (what it needs is not set), `ready`, `running`, `done` or `failed`.
    pub state: String,
    /// Why it is unavailable, or the last result, in words.
    pub note: Option<String>,
    pub facts: Vec<(String, String)>,
    pub status: Read,
    /// Start with the plan's fingerprint resolved; null unless `ready`.
    pub start: Option<Write>,
    /// Cancel with the run id resolved; null unless `running`.
    pub cancel: Option<Write>,
}

/// The Danger zone: the same for every capability.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Danger {
    /// Whether Disable is offered (not for always-on or read-only capabilities).
    pub can_disable: bool,
    /// What Disable does, in words.
    pub effect: String,
    /// Capabilities that go with it, because they require it.
    pub also_removes: Vec<String>,
}

/// `capabilities_options {instance}`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct List {
    pub instance: String,
    pub version: u64,
    pub capabilities: Vec<Row>,
}

/// One capability's row in the list.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub title: String,
    pub about: String,
    /// What it adds to the console: area and view titles, "Access › Secrets".
    pub adds: Vec<String>,
    /// `always`, `on` or `opt_in`, as `capabilities_versions` says.
    pub enablement: String,
    pub on: bool,
    pub declared: bool,
    pub read_only: bool,
    /// The summary, from the resolved values; empty when nothing is set.
    pub summary: String,
    pub attention: Option<Attention>,
    /// What it needs before it can be on: `{capability, why}`.
    pub needs: Vec<Need>,
    pub can_enable: bool,
    pub can_disable: bool,
    /// Capabilities Disable also removes.
    pub also_removes: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Need {
    /// The capability needed, or null for a record need ("a zone in the record").
    pub capability: Option<String>,
    pub why: String,
}

// ---------------------------------------------------------------------------------------------
// Validation.
// ---------------------------------------------------------------------------------------------

/// The problems declarations find in `record`: each declared setting of each capability the
/// record has on, checked for its pattern, `max` and being set when required (and shown), then
/// each declaration's `rules`. Phase 1 (with [`DECLARED`] empty) finds none.
pub fn problems(record: &Instance) -> Vec<Problem> {
    let _ = record;
    // Phase 1 fills this in (the server track); the shape above is the contract.
    Vec::new()
}
