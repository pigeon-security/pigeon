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
pub const DECLARED: &[(&str, &Options)] = &[
    ("publishing", &crate::instances::publishing::OPTIONS),
    ("site_passkeys", &crate::site_passkeys::OPTIONS),
    ("redirects", &crate::instances::redirects::OPTIONS),
    ("ci", &crate::ci::OPTIONS),
    (crate::cloud_scope::NAME, &crate::cloud_scope::OPTIONS),
    (crate::digitalocean::NAME, &crate::digitalocean::OPTIONS),
    (crate::data_store::NAME, &crate::data_store::OPTIONS),
    (crate::catalogue::JOBS, &crate::jobs_audit::OPTIONS),
    (crate::federation::NAME, &crate::federation::OPTIONS),
    (crate::email::NAME, &crate::email::OPTIONS),
    (crate::ingest::NAME, &crate::ingest::OPTIONS),
    // Phase 7: the platform's settings, saved through their own writes (on home).
    ("models", &super::platform_settings::MODELS),
    ("ai-agents", &super::platform_settings::AI_AGENTS),
    ("land", &super::platform_settings::LAND),
];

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
    /// What the list row and the drawer header say needs doing, when no problem does: Jobs'
    /// "Audit setup required" on a linked instance with no audit bucket. Not a [`Problem`], so a
    /// record it speaks of stays valid. Not serialized.
    #[serde(skip)]
    pub attention: Option<Notice>,
}

/// A cross-field rule.
pub type Rule = fn(&Instance) -> Vec<Problem>;

/// Something to do about a record that has the capability on, if anything.
pub type Notice = fn(&Instance) -> Option<Attention>;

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
        attention: None,
    };
}

/// How a capability is on for an instance.
#[derive(Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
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
    /// A select (more than four choices) or a segmented control. `default`: the choice an absent
    /// value means (a redirect's `301`): the resolver shows it for an absent field, and choosing
    /// it writes the setting as absent.
    Choice {
        choices: Choices,
        default: Option<&'static str>,
    },
    /// `false` is written as absent, as the record does.
    Toggle,
    /// Comma-separated in the field; an array in the record.
    List {
        mono: bool,
        pattern: Option<Pattern>,
        max: u16,
    },
    /// A list of rows (redirects), or a map keyed by the `key` column (site.passkeys). A list
    /// whose rows have no one distinct column (federation grants) has `key` empty.
    Rows {
        key: &'static str,
        map: bool,
        max: u16,
        columns: &'static [Setting],
    },
    /// The capability's placement: choices from `catalogue::linked_placements`.
    Placement,
    /// One choice whose options each write several record fields (`data`'s large-file uploads:
    /// Off, Pigeon mints the key, I provide a key). The setting's `path` names the choice, not
    /// a record field; each [`Mode`] says what it writes at each of its paths. The record
    /// matches the first mode whose every write it already holds ([`mode_matches`]); one
    /// matching none (two fields that contradict each other) shows no mode, and the
    /// declaration's rules say why.
    Modes { modes: &'static [Mode] },
    /// Several of a set of choices (federation's read tools): an array in the record, each
    /// element a choice's value; none is absent.
    Multi { choices: Choices },
}

/// One option of a [`Kind::Modes`] setting.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Mode {
    pub value: &'static str,
    pub label: &'static str,
    /// One line under the control while this mode is chosen.
    pub hint: &'static str,
    /// What choosing it writes, each path under the capability's field.
    pub writes: &'static [Put],
    /// The credentials (connection ids) this mode needs: shown while it is chosen, hidden
    /// while another mode is, and set first when a write takes its value from one's answer.
    pub credentials: &'static [&'static str],
}

/// What a mode writes at one path.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Put {
    pub path: &'static str,
    #[serde(flatten)]
    pub value: PutValue,
}

/// A mode's value at one path. Serialized flat into the [`Put`] with `"put": "<name>"`.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(tag = "put", rename_all = "snake_case")]
pub enum PutValue {
    /// Removed from the record (a toggle's `false` too).
    Absent,
    /// `true`.
    True,
    /// This text.
    Text { text: &'static str },
    /// The value at dotted `at` in read `tool`'s answer (taking `instance`), resolved by the
    /// server: the fingerprint of the large-file key just saved. Until it answers one, the
    /// record's own value there; with neither, the mode cannot be chosen yet. Matches any
    /// value that is set.
    Answer {
        tool: &'static str,
        at: &'static str,
    },
}

/// Whether `base` (the capability's field) holds every write of `mode`.
pub fn mode_matches(base: &Value, mode: &Mode) -> bool {
    mode.writes.iter().all(|w| {
        let v = at(base, w.path);
        match w.value {
            PutValue::Absent => !is_set(v),
            PutValue::True => *v == Value::Bool(true),
            PutValue::Text { text } => v.as_str() == Some(text),
            PutValue::Answer { .. } => is_set(v),
        }
    })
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
    /// The peer instances federation may name (`instances_list`): home's are the linked ones,
    /// a linked instance's home.
    Instances,
    /// The read tools federation may share (`federation::READS`).
    FederationTools,
    /// Jobs' audit bucket: "create a new one" or an existing bucket (`app_jobs_audit_plan`).
    JobsAuditBuckets,
    /// The model catalog (`ai_agents_models`' tiers): each provider, and each
    /// `provider/model` it lists.
    Models,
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
    /// Settings saved by one existing write, not the record ([`Saved`]). Answered in the
    /// drawer's `saves`, not its `connections`.
    Saved(Saved),
}

/// Settings whose values are not in the record and whose save is one existing write
/// (phase 7: model defaults, AI agent limits, landing approval). Their current values are read
/// from `read`; the drawer draws them as a group with its own "Save with passkey", which sends
/// `action` with the change built from the group's values (never the record diff bar).
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Saved {
    /// The group's id, unique in the declaration: `defaults`, `limits`, `approval`.
    pub id: &'static str,
    /// The group's heading in the drawer.
    pub label: &'static str,
    pub hint: &'static str,
    /// The `write::ACTIONS` id that saves the group, such as `agents-config`.
    pub action: &'static str,
    /// A read in `ops.rs` READS taking no arguments, whose answer holds the current values.
    pub read: &'static str,
    /// Where each setting's value is in `read`'s answer, dotted, by setting path; a setting not
    /// listed is at its own path.
    pub from: &'static [(&'static str, &'static str)],
    /// How the values go into the write.
    pub into: SaveInto,
    /// Offered on the home instance only (the write is the platform's).
    pub home: bool,
    /// The settings; each `path` is where its value goes in the write's change (`set.planner`,
    /// `max_live_runs`), or for [`SaveInto::Target`] the one toggle's.
    pub settings: &'static [Setting],
}

/// How a [`Saved`] group's values go into its write.
#[derive(Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SaveInto {
    /// Each changed value, as text, at its setting's dotted path in the change.
    Change,
    /// Each changed value, as a whole number, at its setting's dotted path in the change.
    Numbers,
    /// The one toggle as the write's target, `on` or `off`; the change is null.
    Target,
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
    /// Where the probe's answer says the credential is kept outside pigeon, if it can be: a
    /// Data Ingest key in the owning account's Secrets Store. While the answer has text there,
    /// the row says so and offers no Set (pigeon cannot write it).
    pub held: Option<Held>,
    /// Record changes the row offers beside Set, each staged into the drawer's record diff and
    /// saved with it (`instance-put`): Data Ingest's "Use owning account".
    pub offers: &'static [Offer],
}

/// Where a credential is kept outside pigeon, as its probe answers it.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    /// Dotted, in the credential's entry in its probe's answer: the slot's name.
    pub at: &'static str,
    /// The row's sentence, `{value}` replaced by the text at `at`: "Kept in the owning
    /// account's Secrets Store as {value}."
    pub text: &'static str,
}

/// A record change a credential's row offers ([`Credential::offers`]).
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Offer {
    pub id: &'static str,
    /// The button: "Use owning account".
    pub label: &'static str,
    /// What it does, for the row once it is chosen.
    pub hint: &'static str,
    /// Offered only while the credential's entry in its probe's answer has a value at this
    /// dotted path (the server's word that the step applies now).
    pub when: &'static str,
    /// What it writes, each path under the capability's field with `{key}` replaced by the
    /// item's key. A [`PutValue::Answer`]'s `at` is read in the credential's entry in `tool`'s
    /// answer (the item's, for a collection's credential).
    pub writes: &'static [Put],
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
        /// Offered only while the setting at this path (same capability) has a value: the
        /// resolver leaves the check out of the drawer otherwise.
        shown_if: Option<&'static str>,
    },
    /// Plan → approve with passkey → follow → cancel (the Droplet runner check).
    Planned {
        id: &'static str,
        label: &'static str,
        /// As for `Read`.
        shown_if: Option<&'static str>,
        /// The read that answers the plan and the last run.
        status: &'static str,
        start: &'static str,
        cancel: Option<&'static str>,
        /// `(label, dotted path in the status answer)`.
        facts: &'static [(&'static str, &'static str)],
    },
    /// A read check for each item another read lists (Visitors, for each gated site's
    /// hostname): the resolver runs `list {instance}`, takes the array at `items` in its answer,
    /// and answers one read check per item, `tool` called with `instance` and each of `keys`
    /// from the item. `label` names the item's values as `{key}`: "Visitors of {host}". Its
    /// answers are loaded as the drawer opens.
    Each {
        id: &'static str,
        label: &'static str,
        shown_if: Option<&'static str>,
        list: &'static str,
        items: &'static str,
        tool: &'static str,
        keys: &'static [&'static str],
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
            default: None,
        },
        optional: false,
        shown_if: None,
    }
}

/// A fixed choice whose absent value means `default`.
pub const fn choice_default(
    path: &'static str,
    label: &'static str,
    choices: &'static [(&'static str, &'static str)],
    default: &'static str,
) -> Setting {
    Setting {
        kind: Kind::Choice {
            choices: Choices::Fixed(choices),
            default: Some(default),
        },
        ..choice(path, label, choices)
    }
}

/// A choice resolved on the server for the instance.
pub const fn choice_from(path: &'static str, label: &'static str, source: Source) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Choice {
            choices: Choices::From(source),
            default: None,
        },
        optional: false,
        shown_if: None,
    }
}

/// Several choices resolved on the server for the instance, at least one (none is absent).
pub const fn multi_from(path: &'static str, label: &'static str, source: Source) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Multi {
            choices: Choices::From(source),
        },
        optional: false,
        shown_if: None,
    }
}

/// One choice whose options each write several fields.
pub const fn modes(path: &'static str, label: &'static str, modes: &'static [Mode]) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::Modes { modes },
        optional: false,
        shown_if: None,
    }
}

pub const fn optional(s: Setting) -> Setting {
    Setting {
        optional: true,
        ..s
    }
}

/// The capability's placement: absent is the catalogue's default, so it is never missing.
pub const fn placement(hint: &'static str) -> Setting {
    Setting {
        path: "placement",
        label: "Worker placement",
        hint,
        kind: Kind::Placement,
        optional: false,
        shown_if: None,
    }
}

pub const fn list(path: &'static str, label: &'static str, pattern: Pattern, max: u16) -> Setting {
    Setting {
        path,
        label,
        hint: "",
        kind: Kind::List {
            mono: true,
            pattern: Some(pattern),
            max,
        },
        optional: false,
        shown_if: None,
    }
}

/// A text with a pattern and a maximum length.
pub const fn mono_max(
    path: &'static str,
    label: &'static str,
    pattern: Pattern,
    max: u16,
) -> Setting {
    Setting {
        kind: Kind::Text {
            mono: true,
            pattern: Some(pattern),
            max,
        },
        ..mono(path, label, pattern)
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
    /// How it is on (the declaration's [`On`]): `state`, `entry` or `non_empty`.
    pub on_kind: On,
    /// The record value a client writes at `field` to turn it on: `{"state": "enabled"}`, `{}`,
    /// or null for `non_empty`, where adding the first row turns it on.
    pub enable: Value,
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
    /// Settings saved by their own existing write, not the record ([`Saved`]), each group with
    /// its own save. Omitted when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub saves: Vec<SaveAnswer>,
    /// Every op and action name this answer uses, so the shell can allow exactly these beside
    /// its static lists.
    pub reads: Vec<String>,
    pub writes: Vec<String>,
}

/// A [`Saved`] group resolved: its settings' current values from its read, and its write.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SaveAnswer {
    pub id: String,
    pub label: String,
    pub hint: String,
    /// `change`, `numbers` or `target` ([`SaveInto`]).
    pub into: SaveInto,
    /// Each setting with its current value (`record_path` empty: nothing is in the record).
    pub settings: Vec<SettingAnswer>,
    /// The write, target resolved (for `target`, the current `on`/`off`, which the client
    /// replaces), change null: the client fills it from the changed values. Null when
    /// `unavailable`.
    pub save: Option<Write>,
    /// Why the values cannot be shown or saved (the read failed); null when they can.
    pub unavailable: Option<String>,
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
    /// For `modes`: every path (under the capability's field) a mode writes, so a problem on
    /// any of them lands on this setting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    /// For a choice with nothing to choose: why (the Jobs audit plan could not be read; only an
    /// operator may choose). The clients show it in place of the control, with no option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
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
    /// For a `modes` option: one line about it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
    /// For a `modes` option: what choosing it writes, each path's `json` null to write it
    /// absent. The client writes them all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<PutAnswer>,
    /// For a `modes` option: the credential ids it needs, shown while it is chosen.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<String>,
    /// Why it cannot be chosen yet ("Save the large-file key first."); null when it can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl ChoiceAnswer {
    /// A plain choice: its value, label and record value.
    pub fn plain(value: impl Into<String>, label: impl Into<String>, json: Value) -> Self {
        ChoiceAnswer {
            value: value.into(),
            label: label.into(),
            json,
            change: None,
            hint: String::new(),
            writes: Vec::new(),
            credentials: Vec::new(),
            why: None,
        }
    }
}

/// One record write of a `modes` option, resolved.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct PutAnswer {
    pub path: String,
    /// `<field>.<path>`, dotted.
    pub record_path: String,
    /// The value to write; null to write it absent.
    pub json: Value,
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
    /// Where it is kept outside pigeon, as a sentence ([`Credential::held`]); `set` is null
    /// then. Omitted when pigeon keeps it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// The record changes the row offers now ([`Credential::offers`]). Omitted when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offers: Vec<OfferAnswer>,
}

/// An offered record change, resolved: the client stages every `writes` entry into the
/// drawer's record diff (as a mode's), and the drawer's `save` sends it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct OfferAnswer {
    pub id: String,
    pub label: String,
    pub hint: String,
    pub writes: Vec<PutAnswer>,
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
        /// Run as the drawer opens (a [`Check::Each`]'s), not only on "Check now".
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        auto: bool,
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
    /// The dotted record field of each of `also_removes`, in the same order.
    pub also_remove_fields: Vec<String>,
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

/// The problems declarations find in `record`: a settings field no declaration of its
/// capability names ([`misplaced`]); each declared setting of each capability the record has
/// on, checked for its pattern, `max` and being set when required (and shown); then each
/// declaration's `rules`.
pub fn problems(record: &Instance) -> Vec<Problem> {
    let json = serde_json::to_value(record).unwrap_or(Value::Null);
    let mut out = misplaced(record);
    for (name, options) in DECLARED {
        out.extend(problems_of(record, &json, name, options));
    }
    out
}

/// The problems `options`, declared for `capability`, finds in `record` (`json`: the record as
/// it serializes), when the record has it on.
pub fn problems_of(
    record: &Instance,
    json: &Value,
    capability: &str,
    options: &Options,
) -> Vec<Problem> {
    if !crate::catalogue::is_on(record, json, capability, options.on) {
        return Vec::new();
    }
    let base = at(json, &crate::catalogue::field_of(capability));
    let mut out = Vec::new();
    for setting in options.settings {
        check_setting(capability, base, setting, "", &mut out);
    }
    for rule in options.rules {
        out.extend(rule(record));
    }
    out
}

/// Record fields a capability keeps that none of its settings draws: Data Ingest's
/// owning-account generations (staged by its key's offer, at `source_generations.<name>`) and
/// its single-source fields from before named connections; the data store's tier, backup and
/// read location, set through `instance_propose`. [`misplaced`] accepts them beside the paths
/// the declaration names.
pub const KEPT: &[(&str, &[&str])] = &[
    (
        crate::ingest::NAME,
        &["source_generations", "backblaze", "scaleway"],
    ),
    (
        crate::data_store::NAME,
        &["tier", "backup", "read", "dehydrate", "export"],
    ),
    (crate::email::NAME, &["domain", "recipient_mailboxes"]),
];

/// The settings fields (each the first part of a path under the capability's field) that
/// capability `name` may hold: those its declaration names, in a setting (a modes setting's
/// writes, not its own path), a collection, or a credential's offer, and those it keeps
/// ([`KEPT`]). `placement` is every capability's, checked by the catalogue. A capability with
/// no declaration holds nothing else.
pub fn named_fields(name: &str) -> Vec<&'static str> {
    fn first(path: &'static str) -> &'static str {
        path.split('.').next().unwrap_or(path)
    }
    let mut out = vec!["placement"];
    if let Some(o) = declared(name) {
        for s in o.settings {
            match s.kind {
                Kind::Modes { modes } => {
                    out.extend(modes.iter().flat_map(|m| m.writes).map(|w| first(w.path)))
                }
                _ => out.push(first(s.path)),
            }
        }
        for c in o.connections {
            let credentials = match c {
                Connection::Credential(c) => std::slice::from_ref(c),
                Connection::Collection {
                    path, credentials, ..
                } => {
                    out.push(first(path));
                    credentials
                }
                // A saved group's values live outside the record: it names no record field.
                Connection::Saved(_) => continue,
            };
            out.extend(
                credentials
                    .iter()
                    .flat_map(|c| c.offers)
                    .flat_map(|o| o.writes)
                    .map(|w| first(w.path)),
            );
        }
    }
    for (kept, fields) in KEPT {
        if *kept == name {
            out.extend(*fields);
        }
    }
    out.retain(|f| !f.is_empty());
    out.sort_unstable();
    out.dedup();
    out
}

/// What a field holds, for a refusal's words; the messages the catalogue said before the
/// declarations did.
fn field_words(field: &str) -> &str {
    match field {
        "team_id" => "a team_id",
        "spaces" => "a Spaces binding",
        "droplet_health" => "Droplet health checks",
        "multipart_publisher" | "multipart_mint" => "a Data multipart publisher",
        "connections" | "source_generations" => "bucket connections",
        "backblaze" => "a Backblaze source",
        "scaleway" => "a Scaleway ingest source",
        "federation" => "federation grants",
        "audit_bucket" => "an audit bucket",
        "tier" => "a tier",
        "backup" => "a backup",
        "dehydrate" => "a dehydrate state: it is the data store's (data.dehydrate)",
        "export" => "an export: it is the data store's (data.export)",
        "read" => "read: it is the data store's (data.read)",
        "domain" | "addresses" | "forward" => "a domain, addresses or forward",
        other => other,
    }
}

/// A settings field set on a capability that no declaration of it names ([`named_fields`]):
/// refused at that field's path, for every capability the record lists, on or not. A name the
/// catalogue does not know, or one every instance has, is the catalogue's to refuse; a field
/// named more than once by the same words is said once.
pub fn misplaced(record: &Instance) -> Vec<Problem> {
    let mut out: Vec<Problem> = Vec::new();
    for (name, settings) in &record.capabilities {
        if crate::catalogue::find(name).is_none_or(|e| e.always) {
            continue;
        }
        let Ok(Value::Object(fields)) = serde_json::to_value(settings) else {
            continue;
        };
        let named = named_fields(name);
        for field in fields.keys() {
            if named.contains(&field.as_str()) {
                continue;
            }
            let message = format!(
                "The capability \"{name}\" does not accept {}.",
                field_words(field)
            );
            if !out
                .iter()
                .any(|p| p.capability == *name && p.message == message)
            {
                out.push(Problem {
                    capability: name.clone(),
                    path: field.clone(),
                    message,
                });
            }
        }
    }
    out
}

/// The value at dotted `path` under `v` (`""`: `v` itself); null when absent.
pub fn at<'a>(v: &'a Value, path: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    if path.is_empty() {
        return v;
    }
    path.split('.')
        .try_fold(v, |v, key| match v {
            Value::Object(o) => o.get(key),
            Value::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)),
            _ => None,
        })
        .unwrap_or(&NULL)
}

/// Whether `v` counts as set: not null, not an empty string, list or map, not `false`.
pub fn is_set(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// A rows setting's value as rows: a list as it is; a map as its entries, each with its key
/// as the `key` column.
pub fn rows_of(value: &Value, key: &str, map: bool) -> Vec<Value> {
    match value {
        Value::Array(a) => a.clone(),
        Value::Object(o) if map => o
            .iter()
            .map(|(k, v)| {
                let mut row = v.as_object().cloned().unwrap_or_default();
                row.insert(key.to_string(), Value::String(k.clone()));
                Value::Object(row)
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A value as the text a pattern checks: a string, or a number or bool written out.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn join(prefix: &str, path: &str) -> String {
    match (prefix.is_empty(), path.is_empty()) {
        (true, _) => path.to_string(),
        (false, true) => prefix.to_string(),
        (false, false) => format!("{prefix}.{path}"),
    }
}

/// Checks one setting of `capability` against `base` (the value its paths are under), naming
/// problems at `prefix.path`.
fn check_setting(
    capability: &str,
    base: &Value,
    setting: &Setting,
    prefix: &str,
    out: &mut Vec<Problem>,
) {
    if let Some(gate) = setting.shown_if
        && !is_set(at(base, gate))
    {
        return;
    }
    let path = join(prefix, setting.path);
    let problem = |out: &mut Vec<Problem>, path: &str, message: String| {
        out.push(Problem {
            capability: capability.to_string(),
            path: path.to_string(),
            message,
        })
    };
    let label = setting.label;
    // A modes setting names no record field: each mode's writes are the declaration's rules'
    // to check (a record matching no mode contradicts itself, which those rules say).
    if matches!(setting.kind, Kind::Modes { .. }) {
        return;
    }
    let value = at(base, setting.path);
    // A toggle's `false` is written as absent, and a choice with a default (a placement's is
    // the catalogue's) means it when absent: none is ever missing.
    if !is_set(value) {
        if !setting.optional
            && !matches!(
                setting.kind,
                Kind::Toggle
                    | Kind::Placement
                    | Kind::Choice {
                        default: Some(_),
                        ..
                    }
            )
        {
            problem(out, &path, format!("{label} is required."));
        }
        return;
    }
    let text_ok = |text: &str, pattern: &Option<Pattern>, max: u16| -> Option<String> {
        if max > 0 && text.chars().count() > usize::from(max) {
            return Some(format!("{label} is longer than {max} characters."));
        }
        if let Some(p) = pattern
            && !(p.check)(text)
        {
            return Some(if setting.hint.is_empty() {
                format!("{label} is not valid: {text}.")
            } else {
                format!("{label} is not valid: {text}. {}", setting.hint)
            });
        }
        None
    };
    match setting.kind {
        Kind::Text { pattern, max, .. } => match text_of(value) {
            Some(text) => {
                if let Some(why) = text_ok(&text, &pattern, max) {
                    problem(out, &path, why);
                }
            }
            None => problem(out, &path, format!("{label} must be text.")),
        },
        Kind::List { pattern, max, .. } => match value.as_array() {
            Some(items) => {
                for (i, item) in items.iter().enumerate() {
                    let why = match text_of(item) {
                        Some(text) => text_ok(&text, &pattern, max),
                        None => Some(format!("{label} must be a list of text.")),
                    };
                    if let Some(why) = why {
                        problem(out, &join(&path, &i.to_string()), why);
                    }
                }
            }
            None => problem(out, &path, format!("{label} must be a list.")),
        },
        Kind::Choice {
            choices: Choices::Fixed(choices),
            ..
        } => {
            let text = text_of(value).unwrap_or_default();
            if !choices.iter().any(|(v, _)| *v == text) {
                problem(out, &path, format!("{label} cannot be {text}."));
            }
        }
        Kind::Choice { .. } | Kind::Placement => {
            if text_of(value).is_none() {
                problem(out, &path, format!("{label} must be text."));
            }
        }
        Kind::Modes { .. } => {}
        Kind::Multi { choices } => match value.as_array() {
            Some(items) => {
                for (i, item) in items.iter().enumerate() {
                    let text = text_of(item);
                    let ok = match (&text, choices) {
                        (None, _) => false,
                        (Some(t), Choices::Fixed(fixed)) => fixed.iter().any(|(v, _)| v == t),
                        // A resolved source is the server's: the declaration's rules check it.
                        (Some(_), Choices::From(_)) => true,
                    };
                    if !ok {
                        let shown = text.unwrap_or_default();
                        problem(
                            out,
                            &join(&path, &i.to_string()),
                            format!("{label} cannot include {shown}."),
                        );
                    }
                }
            }
            None => problem(out, &path, format!("{label} must be a list.")),
        },
        Kind::Toggle => {
            if !value.is_boolean() {
                problem(out, &path, format!("{label} must be true or false."));
            }
        }
        Kind::Rows {
            key,
            map,
            max,
            columns,
        } => {
            let shaped = if map {
                value.is_object()
            } else {
                value.is_array()
            };
            if !shaped {
                let shape = if map { "a map" } else { "a list" };
                problem(out, &path, format!("{label} must be {shape}."));
                return;
            }
            let rows = rows_of(value, key, map);
            if max > 0 && rows.len() > usize::from(max) {
                problem(out, &path, format!("{label} has more than {max} rows."));
            }
            let mut seen = std::collections::BTreeSet::new();
            for (i, row) in rows.iter().enumerate() {
                let row_path = join(&path, &i.to_string());
                if !key.is_empty()
                    && let Some(k) = text_of(at(row, key))
                    && !seen.insert(k.to_ascii_lowercase())
                {
                    problem(
                        out,
                        &join(&row_path, key),
                        format!("{label}: {k} appears more than once."),
                    );
                }
                for column in columns {
                    check_setting(capability, row, column, &row_path, out);
                }
            }
        }
    }
}
