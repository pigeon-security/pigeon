//! The resolver of capability options (docs/plans/capability-options.md): `capability_options
//! {instance, capability}` answers one declaration ([`options::Options`]) resolved for one
//! instance as a [`Drawer`], and `capabilities_options {instance}` every capability's row as a
//! [`List`]. Both read the approved record, the declaration (a [`options::DECLARED`] line, or the
//! one a remote Worker sends in its manifest), the catalogue, the declared [`Probe`] reads (run
//! through the same checked dispatch as `/app/op`, as the signed-in person),
//! `credentials_expiry` and the instance's link.
//!
//! The work is split so it can be checked without a Workers runtime: [`gather`] does the I/O
//! into [`Facts`], and [`drawer`] and [`list`] are pure over them. A declaration is read in its
//! owned, serialized shape ([`Decl`]), which is the JSON a remote Worker sends, so a local and a
//! remote declaration resolve the same way.
//!
//! Secrets never cross: probes answer state words, and nothing here reads a value.
//!
//! [`Probe`]: options::Probe

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::options::{
    self, Attention, CheckAnswer, ChoiceAnswer, ConnectionAnswer, CredentialAnswer, Danger, Drawer,
    Input, ItemAnswer, List, Need, On, PlannedAnswer, Problem, Read, Row, SettingAnswer, Write, at,
    is_set, rows_of,
};
use super::write::{Change, Target, action};
use crate::catalogue::{self, Placement};
use crate::instances::record::Instance;

/// The read's name: one capability's drawer.
pub const DRAWER: &str = "capability_options";
/// The read's name: every capability's row.
pub const LIST: &str = "capabilities_options";

// ---------------------------------------------------------------------------------------------
// A declaration in its serialized shape: what `Options` serializes to, and what a remote Worker
// sends as `CapabilityManifest.options`. Unknown fields are ignored.
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Decl {
    pub on: On,
    #[serde(default)]
    pub effect: String,
    #[serde(default)]
    pub summary: Vec<SummaryD>,
    #[serde(default)]
    pub settings: Vec<SettingD>,
    #[serde(default)]
    pub connections: Vec<ConnectionD>,
    #[serde(default)]
    pub checks: Vec<CheckD>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SummaryD {
    Value { path: String },
    Rows { path: String, show: String },
    Count { path: String, noun: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SettingD {
    pub path: String,
    pub label: String,
    #[serde(default)]
    pub hint: String,
    #[serde(flatten)]
    pub kind: KindD,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub shown_if: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KindD {
    Text {
        #[serde(default)]
        mono: bool,
        #[serde(default)]
        pattern: Option<PatternD>,
        #[serde(default)]
        max: u16,
    },
    Choice {
        choices: ChoicesD,
        /// The choice an absent value means; older declarations have none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
    },
    Toggle,
    List {
        #[serde(default)]
        mono: bool,
        #[serde(default)]
        pattern: Option<PatternD>,
        #[serde(default)]
        max: u16,
    },
    Rows {
        key: String,
        #[serde(default)]
        map: bool,
        #[serde(default)]
        max: u16,
        columns: Vec<SettingD>,
    },
    Placement,
    Modes {
        modes: Vec<ModeD>,
    },
    Multi {
        choices: ChoicesD,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModeD {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default)]
    pub writes: Vec<PutD>,
    #[serde(default)]
    pub credentials: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PutD {
    pub path: String,
    #[serde(flatten)]
    pub value: PutValueD,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "put", rename_all = "snake_case")]
pub enum PutValueD {
    Absent,
    True,
    Text { text: String },
    Answer { tool: String, at: String },
}

impl ModeD {
    /// Whether `base` holds every write of the mode ([`options::mode_matches`]).
    fn matches(&self, base: &Value) -> bool {
        self.writes.iter().all(|w| {
            let v = at(base, &w.path);
            match &w.value {
                PutValueD::Absent => !is_set(v),
                PutValueD::True => *v == Value::Bool(true),
                PutValueD::Text { text } => v.as_str() == Some(text.as_str()),
                PutValueD::Answer { .. } => is_set(v),
            }
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PatternD {
    pub regex: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ChoicesD {
    Fixed(Vec<(String, String)>),
    From(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionD {
    Credential(Box<CredentialD>),
    Collection {
        id: String,
        path: String,
        noun: String,
        #[serde(default)]
        item: Vec<SettingD>,
        #[serde(default)]
        credentials: Vec<CredentialD>,
    },
    /// Settings saved by their own write ([`options::Saved`]).
    Saved(SavedD),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SavedD {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub hint: String,
    pub action: String,
    pub read: String,
    #[serde(default)]
    pub from: Vec<(String, String)>,
    pub into: options::SaveInto,
    #[serde(default)]
    pub home: bool,
    #[serde(default)]
    pub settings: Vec<SettingD>,
}

impl SavedD {
    /// Where setting `path`'s value is in the read's answer.
    fn source_of<'p>(&'p self, path: &'p str) -> &'p str {
        self.from
            .iter()
            .find(|(p, _)| p == path)
            .map_or(path, |(_, at)| at.as_str())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CredentialD {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub scope: String,
    pub input: InputD,
    #[serde(default)]
    pub shown_if: Option<String>,
    pub status: ProbeD,
    pub set: String,
    #[serde(default)]
    pub verify: Option<String>,
    #[serde(default)]
    pub held: Option<HeldD>,
    #[serde(default)]
    pub offers: Vec<OfferD>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HeldD {
    pub at: String,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OfferD {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub hint: String,
    pub when: String,
    #[serde(default)]
    pub writes: Vec<PutD>,
}

impl CredentialD {
    /// The reads its offers write from ([`PutValueD::Answer`]).
    fn offer_reads(&self) -> impl Iterator<Item = &String> {
        self.offers
            .iter()
            .flat_map(|o| &o.writes)
            .filter_map(|w| match &w.value {
                PutValueD::Answer { tool, .. } => Some(tool),
                _ => None,
            })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputD {
    Single,
    Pair {
        sep: String,
        first: String,
        second: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProbeD {
    pub tool: String,
    pub at: String,
    #[serde(default)]
    pub states: Vec<(String, StateD)>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "state", content = "action", rename_all = "snake_case")]
pub enum StateD {
    Missing,
    Saved,
    Verified,
    NeedsAction(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckD {
    Read {
        id: String,
        label: String,
        tool: String,
        #[serde(default)]
        shown_if: Option<String>,
    },
    Planned {
        id: String,
        label: String,
        #[serde(default)]
        shown_if: Option<String>,
        status: String,
        start: String,
        #[serde(default)]
        cancel: Option<String>,
        #[serde(default)]
        facts: Vec<(String, String)>,
    },
    Each {
        id: String,
        label: String,
        #[serde(default)]
        shown_if: Option<String>,
        list: String,
        items: String,
        tool: String,
        #[serde(default)]
        keys: Vec<String>,
    },
}

impl CheckD {
    /// Whether the check is offered for capability `name` now: its `shown_if` setting has a
    /// value (always, without one).
    fn shown(&self, f: &Facts, name: &str) -> bool {
        let (CheckD::Read { shown_if, .. }
        | CheckD::Planned { shown_if, .. }
        | CheckD::Each { shown_if, .. }) = self;
        shown_if
            .as_ref()
            .is_none_or(|p| is_set(at(f.base(name), p)))
    }
}

impl Decl {
    /// A local declaration in its serialized shape.
    pub fn of(options: &options::Options) -> Decl {
        serde_json::to_value(options)
            .and_then(serde_json::from_value)
            .expect("a declaration reads back as it serializes")
    }

    fn credentials(&self) -> impl Iterator<Item = &CredentialD> {
        self.connections.iter().flat_map(|c| match c {
            ConnectionD::Credential(c) => std::slice::from_ref(&**c),
            ConnectionD::Collection { credentials, .. } => credentials.as_slice(),
            ConnectionD::Saved(_) => &[],
        })
    }

    /// The declaration's [`SavedD`] groups.
    fn saved(&self) -> impl Iterator<Item = &SavedD> {
        self.connections.iter().filter_map(|c| match c {
            ConnectionD::Saved(g) => Some(g),
            _ => None,
        })
    }

    /// The reads its saved groups take their values from (no arguments), for an instance:
    /// only home's when a group is home-only.
    pub fn saved_reads(&self, home: bool) -> Vec<String> {
        dedup(
            self.saved()
                .filter(|g| home || !g.home)
                .map(|g| g.read.clone())
                .collect(),
        )
    }

    /// Every read the resolver runs for this declaration: each credential's status, then each
    /// planned check's.
    pub fn probes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.credentials().map(|c| c.status.tool.clone()).collect();
        out.extend(self.credentials().flat_map(|c| c.offer_reads().cloned()));
        for check in &self.checks {
            match check {
                CheckD::Planned { status, .. } => out.push(status.clone()),
                CheckD::Each { list, .. } => out.push(list.clone()),
                CheckD::Read { .. } => {}
            }
        }
        out.extend(self.answer_reads());
        dedup(out)
    }

    /// The reads whose answers a mode writes from ([`PutValueD::Answer`]).
    fn answer_reads(&self) -> Vec<String> {
        self.settings
            .iter()
            .flat_map(|s| match &s.kind {
                KindD::Modes { modes } => modes.as_slice(),
                _ => &[],
            })
            .flat_map(|m| &m.writes)
            .filter_map(|w| match &w.value {
                PutValueD::Answer { tool, .. } => Some(tool.clone()),
                _ => None,
            })
            .collect()
    }

    /// The modes settings' credentials: for each credential id a mode lists, whether the mode
    /// the record matches now lists it (`base`: the capability's field).
    fn mode_credentials(&self, base: &Value) -> BTreeMap<String, bool> {
        let mut out = BTreeMap::new();
        for s in &self.settings {
            let KindD::Modes { modes } = &s.kind else {
                continue;
            };
            let current = modes.iter().find(|m| m.matches(base));
            for m in modes {
                for c in &m.credentials {
                    let on = current.is_some_and(|cur| cur.credentials.contains(c));
                    *out.entry(c.clone()).or_insert(false) |= on;
                }
            }
        }
        out
    }

    /// Every choice source its settings name.
    pub fn sources(&self) -> Vec<String> {
        fn walk(settings: &[SettingD], out: &mut Vec<String>) {
            for s in settings {
                match &s.kind {
                    KindD::Choice {
                        choices: ChoicesD::From(src),
                        ..
                    }
                    | KindD::Multi {
                        choices: ChoicesD::From(src),
                    } => out.push(src.clone()),
                    KindD::Rows { columns, .. } => walk(columns, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.settings, &mut out);
        for c in &self.connections {
            match c {
                ConnectionD::Collection { item, .. } => walk(item, &mut out),
                ConnectionD::Saved(g) => walk(&g.settings, &mut out),
                ConnectionD::Credential(_) => {}
            }
        }
        dedup(out)
    }
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

/// Whether `tool` is a console read taking `instance` (`ops.rs` READS).
fn instance_read(tool: &str) -> bool {
    super::ops::read_keys(tool).is_some_and(|keys| keys.contains(&"instance"))
}

/// Whether `tool` is a console read taking no arguments (`ops.rs` READS): a saved group's.
pub fn plain_read(tool: &str) -> bool {
    super::ops::read_keys(tool).is_some_and(|keys| keys.is_empty())
}

/// A remote Worker's declaration, checked as it is read: it must parse, and every write it
/// names must be a `write::ACTIONS` id and every read a console read taking `instance`. A
/// credential or check naming any other is dropped. Answers the declaration kept (serialized),
/// and why each part was dropped.
pub fn validate_remote(capability: &str, sent: &Value) -> (Option<Value>, Vec<String>) {
    let mut why = Vec::new();
    let mut decl: Decl = match serde_json::from_value(sent.clone()) {
        Ok(d) => d,
        Err(e) => {
            return (
                None,
                vec![format!("{capability}: its options do not parse: {e}")],
            );
        }
    };
    let credential_ok = |c: &CredentialD, why: &mut Vec<String>| {
        let mut ok = true;
        if action(&c.set).is_none() {
            why.push(format!(
                "{capability}: credential {} names an unknown write {}",
                c.id, c.set
            ));
            ok = false;
        }
        for read in std::iter::once(&c.status.tool)
            .chain(c.verify.as_ref())
            .chain(c.offer_reads())
        {
            if !instance_read(read) {
                why.push(format!(
                    "{capability}: credential {} names an unknown read {read}",
                    c.id
                ));
                ok = false;
            }
        }
        ok
    };
    let mut connections = Vec::new();
    for c in decl.connections.drain(..) {
        match c {
            ConnectionD::Credential(c) => {
                if credential_ok(&c, &mut why) {
                    connections.push(ConnectionD::Credential(c));
                }
            }
            ConnectionD::Collection {
                id,
                path,
                noun,
                item,
                credentials,
            } => {
                let credentials = credentials
                    .into_iter()
                    .filter(|c| credential_ok(c, &mut why))
                    .collect();
                connections.push(ConnectionD::Collection {
                    id,
                    path,
                    noun,
                    item,
                    credentials,
                });
            }
            ConnectionD::Saved(g) => {
                if action(&g.action).is_none() {
                    why.push(format!(
                        "{capability}: saved {} names an unknown write {}",
                        g.id, g.action
                    ));
                } else if !plain_read(&g.read) {
                    why.push(format!(
                        "{capability}: saved {} names an unknown read {}",
                        g.id, g.read
                    ));
                } else {
                    connections.push(ConnectionD::Saved(g));
                }
            }
        }
    }
    decl.connections = connections;
    decl.checks.retain(|check| {
        let (id, reads, writes): (&str, Vec<&String>, Vec<&String>) = match check {
            CheckD::Read { id, tool, .. } => (id, vec![tool], vec![]),
            CheckD::Planned {
                id,
                status,
                start,
                cancel,
                ..
            } => (
                id,
                vec![status],
                std::iter::once(start).chain(cancel).collect(),
            ),
            CheckD::Each { id, list, tool, .. } => (id, vec![list, tool], vec![]),
        };
        let bad: Vec<String> = reads
            .into_iter()
            .filter(|r| !instance_read(r))
            .map(|r| format!("read {r}"))
            .chain(
                writes
                    .into_iter()
                    .filter(|w| action(w).is_none())
                    .map(|w| format!("write {w}")),
            )
            .collect();
        for b in &bad {
            why.push(format!("{capability}: check {id} names an unknown {b}"));
        }
        bad.is_empty()
    });
    (serde_json::to_value(&decl).ok(), why)
}

// ---------------------------------------------------------------------------------------------
// What the resolver reads, gathered first.
// ---------------------------------------------------------------------------------------------

/// Everything [`drawer`] and [`list`] read, gathered by [`gather`] (or built by hand in a test).
pub struct Facts<'a> {
    pub record: &'a Instance,
    /// The record as it serializes: the dotted paths of the declarations are in this shape.
    pub json: Value,
    /// Each probe's answer, by read name; a read that failed is absent.
    pub probes: BTreeMap<String, Value>,
    /// `credentials_expiry`'s answer; null when not read.
    pub expiry: Value,
    /// The capabilities the instance's link lacks a scope for (`linked_status`'s `relink_for`).
    pub relink_for: Vec<String>,
    /// Each choice source's options, by source name (`sites`, `zones`, ...).
    pub sources: BTreeMap<String, Vec<ChoiceAnswer>>,
    /// The declarations of capabilities with no `DECLARED` line: a remote Worker's, checked.
    pub remote: BTreeMap<String, Decl>,
    /// What each hosted capability adds to the console, as "Area › View".
    pub sections: BTreeMap<String, Vec<String>>,
    /// Each hosted capability's secret slots (`Capability::secrets()`), by capability name:
    /// on home, where `secret-set` writes them, each is a credential in that capability's
    /// drawer, its state from `secrets_list`.
    pub slots: BTreeMap<String, Vec<SlotD>>,
    /// Why a choice source has nothing to choose, by source name (the Jobs audit plan's
    /// refusal; only an operator may choose).
    pub unavailable: BTreeMap<String, String>,
    /// The choice sources that do not apply to this instance at all (Jobs' audit bucket on
    /// home): a setting choosing from one is not shown.
    pub inapplicable: Vec<String>,
    /// The reads that did not answer within their time box ([`LOOKUP_MS`]): a capability
    /// whose state depends on one answers "couldn't check" instead of guessing from a gap.
    pub late: Vec<String>,
}

/// How long one live lookup (a probe, the expiry, a choice source, the link) may take while
/// the two reads gather, in ms. The lookups run at once, so the whole gather stays near this,
/// well under the console's own [`crate::console::READ_MS`].
pub const LOOKUP_MS: u64 = 3_000;

/// What a capability's pill says when one of its reads ran out of time.
pub const LATE: &str = "Couldn't check just now. Open it to try again.";

/// A secret slot a capability declares: its name and the services that may read it.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotD {
    pub name: String,
    pub scopes: Vec<String>,
}

impl<'a> Facts<'a> {
    /// The facts of `record` alone: no probe answers, no expiry, no link, no remote
    /// declaration; the choice sources the record itself answers (sites, zones, federation's
    /// tools).
    pub fn new(record: &'a Instance) -> Self {
        let json = serde_json::to_value(record).unwrap_or(Value::Null);
        let plain = |items: Vec<String>| -> Vec<ChoiceAnswer> {
            items
                .into_iter()
                .map(|v| ChoiceAnswer::plain(v.clone(), v.clone(), Value::String(v)))
                .collect()
        };
        let mut sources = BTreeMap::new();
        sources.insert(
            "sites".to_string(),
            plain(record.sites.iter().map(|s| s.name.clone()).collect()),
        );
        sources.insert("zones".to_string(), plain(record.zones.clone()));
        sources.insert(
            "federation_tools".to_string(),
            plain(
                crate::federation::READS
                    .iter()
                    .map(|t| t.to_string())
                    .collect(),
            ),
        );
        Facts {
            record,
            json,
            probes: BTreeMap::new(),
            expiry: Value::Null,
            relink_for: Vec::new(),
            sources,
            remote: BTreeMap::new(),
            sections: BTreeMap::new(),
            slots: BTreeMap::new(),
            unavailable: BTreeMap::new(),
            inapplicable: Vec::new(),
            late: Vec::new(),
        }
    }

    /// Capability `name`'s declaration: its `DECLARED` line, else a remote Worker's.
    pub fn decl(&self, name: &str) -> Option<Decl> {
        if name == crate::email::NAME
            && crate::email::settings(self.record).is_some_and(|s| s.recipient_mailboxes)
        {
            return Some(Decl::of(&crate::email::RECIPIENT_OPTIONS));
        }
        options::declared(name)
            .map(Decl::of)
            .or_else(|| self.remote.get(name).cloned())
    }

    fn on(&self, name: &str) -> bool {
        let how = match self.decl(name) {
            Some(d) => d.on,
            None => catalogue::on_of(name),
        };
        catalogue::is_on(self.record, &self.json, name, how)
    }

    fn base(&self, name: &str) -> &Value {
        at(&self.json, &catalogue::field_of(name))
    }
}

// ---------------------------------------------------------------------------------------------
// The capabilities the console lists, and what it says of each.
// ---------------------------------------------------------------------------------------------

/// Every capability `capabilities_options` answers, in the console's order: the profile ones,
/// then each catalogue entry not among them.
pub fn names() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = catalogue::PROFILES.iter().map(|p| p.name).collect();
    for e in catalogue::CATALOGUE {
        if !out.contains(&e.name) {
            out.push(e.name);
        }
    }
    out
}

/// Whether `name` is known: a profile capability or a catalogue entry.
pub fn known(name: &str) -> bool {
    catalogue::profile(name).is_some() || catalogue::find(name).is_some()
}

/// A capability's title, for the drawer and the row.
pub fn title(name: &str) -> String {
    const NAMED: &[(&str, &str)] = &[
        ("digitalocean", "DigitalOcean"),
        (crate::cloud_scope::NAME, "Cloud Gateway"),
        (crate::federation::NAME, "MCP Federation"),
        ("ci", "CI"),
        ("ai-agents", "AI agents"),
        (crate::email::NAME, "Email"),
        (crate::data_store::MAIL_IMPORT, "Mail import"),
    ];
    if let Some((_, t)) = NAMED.iter().find(|(n, _)| *n == name) {
        return (*t).to_string();
    }
    let words = name.replace(['-', '_'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn about(name: &str) -> String {
    catalogue::find(name)
        .map(|e| e.about)
        .filter(|a| !a.is_empty())
        .or_else(|| catalogue::profile(name).map(|p| p.about))
        .unwrap_or_default()
        .to_string()
}

/// Whether the record cannot change `name` here: a catalogue capability the console does not
/// offer on this instance (on home, the platform's own and those on by default; elsewhere those
/// every instance has, the home-only ones and those not yet on linked instances).
fn read_only(record: &Instance, name: &str) -> bool {
    if catalogue::profile(name).is_some() {
        return false;
    }
    match catalogue::find(name) {
        Some(e) if catalogue::is_home(record) => e.always || !e.opt_in,
        Some(e) => e.always || !e.linked,
        None => false,
    }
}

fn enablement(name: &str) -> String {
    match catalogue::find(name).filter(|_| catalogue::profile(name).is_none()) {
        Some(e) => serde_json::to_value(e.enablement())
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        None => "on".to_string(),
    }
}

/// What `name` adds to the console: the views its profile registers for this record, and the
/// sections its hosted capability declares.
fn adds(f: &Facts, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(scope) = crate::instances::tools::Scope::new(f.record) {
        for v in scope.views().iter().filter(|v| v.capability == name) {
            let area = super::sections::area_named(v.view.area).map_or(v.view.area, |a| a.title);
            out.push(format!("{area} › {}", v.view.title));
        }
    }
    out.extend(f.sections.get(name).cloned().unwrap_or_default());
    dedup(out)
}

/// The Danger zone's sentence.
fn effect(f: &Facts, name: &str, decl: Option<&Decl>, also: &[String]) -> String {
    if let Some(e) = decl.map(|d| d.effect.as_str()).filter(|e| !e.is_empty()) {
        return e.to_string();
    }
    if let Some(e) = catalogue::profile(name)
        .map(|p| p.effect)
        .filter(|e| !e.is_empty())
    {
        return e.to_string();
    }
    let all: Vec<String> = std::iter::once(name.to_string())
        .chain(also.iter().cloned())
        .collect();
    let views: Vec<String> = all.iter().flat_map(|n| adds(f, n)).collect();
    let tools = all.join(" and ");
    if views.is_empty() {
        format!(
            "Removes {tools} from this instance's record and MCP tools. Nothing in the account is deleted."
        )
    } else {
        format!(
            "Removes {} from this instance's console and {tools} from its MCP tools. Nothing in \
             the account is deleted.",
            views.join(", ")
        )
    }
}

/// What Disable of `name` also removes: the capabilities that require it and are on.
fn also_removes(f: &Facts, name: &str) -> Vec<String> {
    catalogue::dependents(name)
        .into_iter()
        .filter(|d| f.on(d))
        .map(str::to_string)
        .collect()
}

/// The drawer's header facts: a catalogue capability's placement, Worker and what it requires;
/// a profile capability's own.
fn header(record: &Instance, name: &str) -> Vec<(String, String)> {
    if let Some(p) = catalogue::profile(name) {
        return (p.facts)(record);
    }
    let mut out = Vec::new();
    if let Some((placement, worker)) = catalogue::placement(record, name) {
        out.push(("Placement".to_string(), placement.as_str().to_string()));
        if let Some(w) = worker {
            out.push(("Worker".to_string(), w));
        }
    }
    if let Some(e) = catalogue::find(name).filter(|e| !e.requires.is_empty()) {
        out.push(("Needs".to_string(), e.requires.join(", ")));
    }
    out
}

/// The list row's summary when nothing is declared: a profile's first fact, or a placement the
/// instance chose.
fn plain_summary(record: &Instance, name: &str) -> String {
    if let Some(p) = catalogue::profile(name) {
        return (p.facts)(record)
            .into_iter()
            .next()
            .map(|(_, v)| v)
            .unwrap_or_default();
    }
    match catalogue::find(name) {
        Some(e) if e.offers_choice() && !catalogue::is_home(record) => {
            catalogue::placement(record, name)
                .map(|(p, _)| p.as_str().to_string())
                .unwrap_or_default()
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Resolving one declaration.
// ---------------------------------------------------------------------------------------------

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (false, true) => a.to_string(),
        (false, false) => format!("{a}.{b}"),
    }
}

/// A fixed choice's value as the record stores it: a number when it reads as one (a redirect's
/// `301`), `true`/`false` as a bool, else the text.
fn stored(v: &str) -> Value {
    if let Ok(n) = v.parse::<i64>() {
        return json!(n);
    }
    match v {
        "true" => json!(true),
        "false" => json!(false),
        _ => json!(v),
    }
}

fn kind_name(k: &KindD) -> &'static str {
    match k {
        KindD::Text { .. } => "text",
        KindD::Choice { .. } => "choice",
        KindD::Toggle => "toggle",
        KindD::List { .. } => "list",
        KindD::Rows { .. } => "rows",
        KindD::Placement => "placement",
        KindD::Modes { .. } => "modes",
        KindD::Multi { .. } => "multi",
    }
}

/// The placement an absent `placement` means for `name` on `record`: on home what is
/// deployed; on a linked instance the data store's (and what runs with it) own Worker, every
/// other capability inline (`catalogue::placement`).
fn placement_default(record: &Instance, e: &catalogue::Entry) -> Placement {
    if catalogue::is_home(record) {
        e.home
    } else if crate::data_store::planned_apart(e.name) {
        Placement::OwnWorker
    } else {
        Placement::Inline
    }
}

/// The placements `name` may take here, the default's `json` null (written as absent).
fn placement_choices(record: &Instance, name: &str) -> Vec<ChoiceAnswer> {
    let Some(e) = catalogue::find(name) else {
        return Vec::new();
    };
    let default = placement_default(record, e);
    let offered: &[Placement] = if catalogue::is_home(record) {
        std::slice::from_ref(&e.home)
    } else {
        catalogue::linked_placements(e)
    };
    offered
        .iter()
        .map(|p| {
            ChoiceAnswer::plain(
                p.as_str(),
                match p {
                    Placement::Inline => "Inline",
                    Placement::OwnWorker => "Separate Worker",
                },
                if *p == default {
                    Value::Null
                } else {
                    json!(p.as_str())
                },
            )
        })
        .collect()
}

/// A value as the clients show it: for a choice, the `value` of the choice the record holds
/// (`302` → `"302"`; a default written out, `301`, too), or of the choice that stands for
/// absent (`json` null); else as stored.
fn display(kind: &KindD, raw: &Value, choices: &[ChoiceAnswer]) -> Value {
    match kind {
        KindD::Multi { .. } => match raw {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| display(&KindD::Placement, item, choices))
                    .collect(),
            ),
            _ => raw.clone(),
        },
        KindD::Choice { .. } | KindD::Placement => choices
            .iter()
            .find(|c| c.json == *raw)
            .or_else(|| {
                choices
                    .iter()
                    .find(|c| !raw.is_null() && stored(&c.value) == *raw)
            })
            .map(|c| Value::String(c.value.clone()))
            .unwrap_or_else(|| raw.clone()),
        _ => raw.clone(),
    }
}

/// A row with each choice column in its display form.
fn display_row(f: &Facts, name: &str, columns: &[SettingD], mut row: Value) -> Value {
    for c in columns {
        let shown = setting(f, name, c, &row, "").value;
        if let Some(o) = row.as_object_mut()
            && !shown.is_null()
        {
            o.insert(c.path.clone(), shown);
        }
    }
    row
}

/// One setting resolved: `base` is the value its path is under; `field` the record path of
/// `base` (empty for a rows column or a collection item, whose paths are relative).
fn setting(f: &Facts, name: &str, s: &SettingD, base: &Value, field: &str) -> SettingAnswer {
    let raw = at(base, &s.path);
    let (mono, pattern, max) = match &s.kind {
        KindD::Text { mono, pattern, max } | KindD::List { mono, pattern, max } => {
            (*mono, pattern.as_ref().map(|p| p.regex.clone()), *max)
        }
        KindD::Rows { max, .. } => (false, None, *max),
        _ => (false, None, 0),
    };
    let choices = match &s.kind {
        KindD::Choice {
            choices: ChoicesD::Fixed(c),
            default,
        } => c
            .iter()
            .map(|(v, l)| {
                ChoiceAnswer::plain(
                    v.clone(),
                    l.clone(),
                    if default.as_ref() == Some(v) {
                        Value::Null
                    } else {
                        stored(v)
                    },
                )
            })
            .collect(),
        KindD::Choice {
            choices: ChoicesD::From(src),
            ..
        }
        | KindD::Multi {
            choices: ChoicesD::From(src),
        } => {
            let mut found = f.sources.get(src).cloned().unwrap_or_default();
            // A value the record holds that the source does not answer is kept as a choice,
            // so the control shows it and leaving it alone keeps it.
            let held: Vec<&Value> = match raw {
                Value::Array(items) => items.iter().collect(),
                v if is_set(v) => vec![v],
                _ => Vec::new(),
            };
            for v in held {
                if let Some(t) = text(v)
                    && !found.iter().any(|c| c.json == *v || c.value == t)
                {
                    found.push(ChoiceAnswer::plain(t.clone(), t, v.clone()));
                }
            }
            found
        }
        KindD::Multi {
            choices: ChoicesD::Fixed(c),
        } => c
            .iter()
            .map(|(v, l)| ChoiceAnswer::plain(v.clone(), l.clone(), stored(v)))
            .collect(),
        KindD::Placement => placement_choices(f.record, name),
        KindD::Modes { modes } => modes
            .iter()
            .map(|m| mode_choice(f, name, m, base, field))
            .collect(),
        _ => Vec::new(),
    };
    let source = match &s.kind {
        KindD::Choice {
            choices: ChoicesD::From(src),
            ..
        }
        | KindD::Multi {
            choices: ChoicesD::From(src),
        } => Some(src.as_str()),
        _ => None,
    };
    let unavailable = source.filter(|_| choices.is_empty()).map(|src| {
        f.unavailable
            .get(src)
            .cloned()
            .unwrap_or_else(|| "There is nothing to choose here yet.".to_string())
    });
    let applies = source.is_none_or(|src| !f.inapplicable.iter().any(|i| i == src));
    let (key, map, columns, value) = match &s.kind {
        KindD::Rows {
            key, map, columns, ..
        } => (
            Some(key.clone()),
            *map,
            columns
                .iter()
                .map(|c| SettingAnswer {
                    value: Value::Null,
                    ..setting(f, name, c, &Value::Null, "")
                })
                .collect(),
            if is_set(raw) {
                Value::Array(
                    rows_of(raw, key, *map)
                        .into_iter()
                        .map(|row| display_row(f, name, columns, row))
                        .collect(),
                )
            } else {
                Value::Null
            },
        ),
        KindD::Modes { modes } => (
            None,
            false,
            Vec::new(),
            modes
                .iter()
                .find(|m| m.matches(base))
                .map_or(Value::Null, |m| Value::String(m.value.clone())),
        ),
        _ => (None, false, Vec::new(), display(&s.kind, raw, &choices)),
    };
    let fields = match &s.kind {
        KindD::Modes { modes } => dedup(
            modes
                .iter()
                .flat_map(|m| m.writes.iter().map(|w| w.path.clone()))
                .collect(),
        ),
        _ => Vec::new(),
    };
    SettingAnswer {
        path: s.path.clone(),
        record_path: join(field, &s.path),
        label: s.label.clone(),
        hint: s.hint.clone(),
        kind: kind_name(&s.kind).to_string(),
        mono,
        pattern,
        max,
        optional: s.optional,
        shown_if: s.shown_if.clone(),
        shown: applies && s.shown_if.as_ref().is_none_or(|p| is_set(at(base, p))),
        value,
        choices,
        key,
        map,
        columns,
        fields,
        unavailable,
    }
}

/// One mode of a modes setting resolved: what it writes, each path's value; a write from a
/// read's answer takes that answer, else the record's own value; with neither, the mode
/// cannot be chosen yet, and `why` says which credential to set first.
fn mode_choice(f: &Facts, name: &str, m: &ModeD, base: &Value, field: &str) -> ChoiceAnswer {
    let mut why = None;
    let writes = m
        .writes
        .iter()
        .map(|w| {
            let json = match &w.value {
                PutValueD::Absent => Value::Null,
                PutValueD::True => Value::Bool(true),
                PutValueD::Text { text } => Value::String(text.clone()),
                PutValueD::Answer { tool, at: path } => {
                    let answered = f
                        .probes
                        .get(tool)
                        .map(|a| at(a, path))
                        .filter(|v| is_set(v));
                    let held = Some(at(base, &w.path)).filter(|v| is_set(v));
                    match answered.or(held) {
                        Some(v) => v.clone(),
                        None => {
                            why = Some(match m.credentials.first() {
                                Some(c) => {
                                    format!("Save the {} first.", credential_label(f, name, c))
                                }
                                None => "It cannot be chosen yet.".to_string(),
                            });
                            Value::Null
                        }
                    }
                }
            };
            options::PutAnswer {
                path: w.path.clone(),
                record_path: join(field, &w.path),
                json,
            }
        })
        .collect();
    ChoiceAnswer {
        hint: m.hint.clone(),
        writes,
        credentials: m.credentials.clone(),
        why,
        ..ChoiceAnswer::plain(m.value.clone(), m.label.clone(), Value::Null)
    }
}

/// Credential `id`'s label in `name`'s declaration, lowercased at its first letter
/// ("large-file key"); else the id.
fn credential_label(f: &Facts, name: &str, id: &str) -> String {
    let label = f
        .decl(name)
        .and_then(|d| {
            d.credentials()
                .find(|c| c.id == id)
                .map(|c| c.label.clone())
        })
        .unwrap_or_else(|| id.to_string());
    let mut l = label.chars();
    l.next()
        .map(|c| c.to_lowercase().chain(l).collect())
        .unwrap_or_default()
}

/// The entry for `key` in a probe's answer: the answer's own field `key`, or the item named
/// `key` (by `name` or `id`) in the answer or in one of its lists.
fn entry<'v>(answer: &'v Value, key: &str) -> Option<&'v Value> {
    let named = |items: &'v Vec<Value>| {
        items
            .iter()
            .find(|i| i["name"].as_str() == Some(key) || i["id"].as_str() == Some(key))
    };
    match answer {
        Value::Array(items) => named(items),
        Value::Object(o) => o
            .get(key)
            .filter(|v| v.is_object())
            .or_else(|| o.values().filter_map(Value::as_array).find_map(named)),
        _ => None,
    }
}

/// A write `id` ready to send for capability `name`, its target resolved; `Err` says what is
/// first.
fn write(
    f: &Facts,
    id: &str,
    name: &str,
    credential: Option<&str>,
    item: Option<(&str, Option<&Value>)>,
    change: Value,
) -> Result<Write, String> {
    let a = action(id).ok_or_else(|| format!("{id} is not a write"))?;
    let instance = f.record.id.as_str();
    let version = f.record.version;
    let target = match a.target {
        Target::Instance => json!(instance),
        Target::DigitalOceanTeam => {
            let team = text(at(f.base(name), "team_id")).ok_or("Save the team ID first.")?;
            json!({"instance": instance, "team_id": team, "version": version})
        }
        Target::IngestComputeStore => {
            let (key, found) = item.ok_or("Add the connection first.")?;
            let generation = found.map_or(Value::Null, |e| e["compute"]["generation"].clone());
            json!({"instance": instance, "name": key, "version": version, "generation": generation})
        }
        Target::IngestConnection | Target::IngestCompute => {
            let (key, found) = item.ok_or("Add the connection first.")?;
            // A compute key's generation and fingerprint are its own, under `compute`.
            let compute = a.target == Target::IngestCompute;
            let found = if compute {
                found.map(|e| &e["compute"])
            } else {
                found
            };
            let generation = found.map_or(Value::Null, |e| e["generation"].clone());
            let mut t = json!({"instance": instance, "name": key, "version": version, "generation": generation});
            if compute {
                t["fingerprint"] = found
                    .and_then(|e| text(&e["fingerprint"]))
                    .map(Value::String)
                    .ok_or_else(|| match found.and_then(|e| text(&e["slot"])) {
                        Some(slot) => format!(
                            "Create the secret {slot} in the linked account's Secrets Store \
                             (Workers scope), then reload to register it."
                        ),
                        None => "Register the connection's key first.".to_string(),
                    })?;
            }
            t
        }
        Target::Secret => json!(credential.ok_or("This write needs a secret's name.")?),
        Target::Fixed(word) => json!(word),
        _ => return Err("This write cannot be prepared here.".into()),
    };
    Ok(Write {
        action: a.id.to_string(),
        title: a.title.to_string(),
        destructive: a.destructive,
        target,
        change,
    })
}

/// The store-and-register write that stands in for compute register action `set` while its
/// slot is still empty.
fn store_action(set: &str) -> Option<&'static str> {
    if set == crate::ingest::scaleway_compute::SET {
        Some(crate::ingest::scaleway_compute::STORE)
    } else if set == crate::ingest::digitalocean_compute::SET {
        Some(crate::ingest::digitalocean_compute::STORE)
    } else {
        None
    }
}

/// One credential resolved, for the item `item` (its key, and its entry in the probe's
/// answer) of a collection, or for the capability itself.
fn credential(
    f: &Facts,
    name: &str,
    c: &CredentialD,
    base: &Value,
    item: Option<&str>,
) -> CredentialAnswer {
    let answer = f.probes.get(&c.status.tool);
    let found = match (answer, item) {
        (Some(a), Some(key)) => entry(a, key),
        (Some(a), None) => Some(a),
        (None, _) => None,
    };
    let word = found.and_then(|e| text(at(e, &c.status.at)));
    let state = word
        .and_then(|w| c.status.states.iter().find(|(s, _)| *s == w))
        .map_or(StateD::Missing, |(_, s)| s.clone());
    // The probe did not answer (late, or it failed): say so, never "Not set" from a gap.
    let unknown = answer.is_none();
    let (state, action_text) = match state {
        _ if unknown => ("unknown", Some(LATE.to_string())),
        StateD::Missing => ("missing", None),
        StateD::Saved => ("saved", None),
        StateD::Verified => ("verified", None),
        StateD::NeedsAction(a) => ("needs_action", Some(a)),
    };
    let expires_ms = f.expiry["credentials"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["name"].as_str() == Some(c.id.as_str()))
        .and_then(|row| row["expiry"]["at_ms"].as_u64());
    let item_target = item.map(|k| (k, found.filter(|_| answer.is_some())));
    // A write whose change is nothing (a compute key registered from its Secrets Store slot)
    // carries `{}`: the client sends it as it is, with no value to type.
    let change = match action(&c.set).map(|a| a.change) {
        Some(Change::Nothing) => json!({}),
        _ => Value::Null,
    };
    // Kept outside pigeon (the owning account's Secrets Store): the row says where, and there
    // is no Set, since pigeon cannot write it.
    let held = c.held.as_ref().and_then(|h| {
        let value = text(at(found?, &h.at))?;
        Some(h.text.replace("{value}", &value))
    });
    // A compute key with no secret in its next slot yet is stored and registered in one write;
    // once the secret is there, Register pins it as before.
    let set_id = match store_action(&c.set) {
        Some(store) if found.is_some_and(|e| !e["compute"]["fingerprint"].is_string()) => store,
        _ => c.set.as_str(),
    };
    let change = if set_id == c.set { change } else { Value::Null };
    // A key kept in the owning account is still set from here: the write stores it in that
    // account's slot. Only an unanswered probe leaves nothing to write against.
    let (set, why) = if unknown {
        (None, None)
    } else {
        match write(f, set_id, name, Some(&c.id), item_target, change) {
            Ok(w) => (Some(w), None),
            Err(why) => (None, Some(why)),
        }
    };
    let offers = c
        .offers
        .iter()
        .filter_map(|o| offer(f, name, c, o, found, item))
        .collect();
    let verify = c.verify.as_ref().map(|op| {
        let mut args = json!({ "instance": f.record.id });
        if let Some(key) = item
            && super::ops::read_keys(op).is_some_and(|k| k.contains(&"connection"))
        {
            args["connection"] = json!(key);
        }
        Read {
            op: op.clone(),
            args,
        }
    });
    CredentialAnswer {
        id: c.id.clone(),
        label: c.label.clone(),
        scope: c.scope.clone(),
        input: match &c.input {
            InputD::Single => Input::Single,
            InputD::Pair { sep, first, second } => Input::Pair {
                sep: intern(sep),
                first: intern(first),
                second: intern(second),
            },
        },
        // Shown while `shown_if` holds, unless the probe answered for it with no state at all:
        // it does not apply there (a compute key on a provider with none, the large-file key
        // where large-file uploads are not offered).
        shown: c.shown_if.as_ref().is_none_or(|p| is_set(at(base, p)))
            && found.is_none_or(|e| !at(e, &c.status.at).is_null()),
        state: state.to_string(),
        action: action_text,
        expires_ms,
        set,
        verify,
        why,
        held,
        offers,
    }
}

/// Offer `o` of credential `c`, resolved, when the server's answer says it applies now (a value
/// at its `when` in the credential's entry `found`): each write's path with `{key}` replaced by
/// the item's key, and its value. A write whose answer is not there yet drops the offer.
fn offer(
    f: &Facts,
    name: &str,
    c: &CredentialD,
    o: &OfferD,
    found: Option<&Value>,
    item: Option<&str>,
) -> Option<options::OfferAnswer> {
    if !is_set(at(found?, &o.when)) {
        return None;
    }
    let field = catalogue::field_of(name);
    let writes = o
        .writes
        .iter()
        .map(|w| {
            let path = w.path.replace("{key}", item.unwrap_or_default());
            let json = match &w.value {
                PutValueD::Absent => Value::Null,
                PutValueD::True => Value::Bool(true),
                PutValueD::Text { text } => Value::String(text.clone()),
                PutValueD::Answer { tool, at: dotted } => {
                    // The credential's own entry in its probe's answer; another read's, by the
                    // item's key there.
                    let holder = if *tool == c.status.tool {
                        found
                    } else {
                        let answer = f.probes.get(tool)?;
                        match item {
                            Some(key) => entry(answer, key),
                            None => Some(answer),
                        }
                    };
                    let v = at(holder?, dotted);
                    if !is_set(v) {
                        return None;
                    }
                    v.clone()
                }
            };
            Some(options::PutAnswer {
                record_path: join(&field, &path),
                path,
                json,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(options::OfferAnswer {
        id: o.id.clone(),
        label: o.label.clone(),
        hint: o.hint.clone(),
        writes,
    })
}

/// A remote declaration's words as `&'static str`, kept once each (the answer's `Input` is
/// the contract's static type).
fn intern(s: &str) -> &'static str {
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(known) = seen.get(s) {
        return known;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    seen.insert(leaked);
    leaked
}

/// The read whose answer says which secret slots are set.
const SECRETS_LIST: &str = "secrets_list";
/// The write that sets a secret slot.
const SECRET_SET: &str = "secret-set";

/// The credentials every capability has beside its declaration: its secret slots, each set
/// through `secret-set` and read from `secrets_list`; and, when the instance's link lacks the
/// capability's scope, a row that says to re-link.
fn standing(f: &Facts, name: &str) -> Vec<CredentialAnswer> {
    let listed = f.probes.get(SECRETS_LIST).and_then(Value::as_array);
    let mut out: Vec<CredentialAnswer> = f
        .slots
        .get(name)
        .into_iter()
        .flatten()
        .map(|slot| {
            let set = listed
                .into_iter()
                .flatten()
                .find(|l| l["name"].as_str() == Some(slot.name.as_str()))
                .is_some_and(|l| l["set"] == true);
            let expires_ms = f.expiry["credentials"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["name"].as_str() == Some(slot.name.as_str()))
                .and_then(|row| row["expiry"]["at_ms"].as_u64());
            let (set_write, why) =
                match write(f, SECRET_SET, name, Some(&slot.name), None, Value::Null) {
                    Ok(w) => (Some(w), None),
                    Err(why) => (None, Some(why)),
                };
            CredentialAnswer {
                id: slot.name.clone(),
                label: slot.name.clone(),
                scope: slot.scopes.join(", "),
                input: Input::Single,
                shown: true,
                state: if set { "saved" } else { "missing" }.to_string(),
                action: None,
                expires_ms,
                set: set_write,
                verify: None,
                why,
                held: None,
                offers: Vec::new(),
            }
        })
        .collect();
    if f.relink_for.iter().any(|c| c == name) {
        out.push(CredentialAnswer {
            id: "cloudflare-link".into(),
            label: "Cloudflare link".into(),
            scope: String::new(),
            input: Input::Single,
            shown: true,
            state: "needs_action".into(),
            action: Some(format!("Re-link to allow {}", title(name))),
            expires_ms: None,
            set: None,
            verify: None,
            why: Some(
                "Re-link the instance from its Overview, allowing the scope it asks for.".into(),
            ),
            held: None,
            offers: Vec::new(),
        });
    }
    out
}

fn connections(f: &Facts, name: &str, decl: &Decl) -> Vec<ConnectionAnswer> {
    let base = f.base(name);
    let field = catalogue::field_of(name);
    // A credential a mode needs is shown only while the record matches a mode that lists it.
    let gated = decl.mode_credentials(base);
    decl.connections
        .iter()
        .filter_map(|c| {
            Some(match c {
                // Answered in the drawer's `saves`.
                ConnectionD::Saved(_) => return None,
                ConnectionD::Credential(c) => {
                    let mut answer = credential(f, name, c, base, None);
                    if let Some(on) = gated.get(&c.id) {
                        answer.shown &= *on;
                    }
                    ConnectionAnswer::Credential(Box::new(answer))
                }
                ConnectionD::Collection {
                    id,
                    path,
                    noun,
                    item,
                    credentials,
                } => {
                    let raw = at(base, path);
                    let items = rows_of(raw, "name", raw.is_object())
                        .into_iter()
                        .filter_map(|row| {
                            let key = text(&row["name"])?;
                            // The key is the item's title, not one of its facts.
                            let facts = item
                                .iter()
                                .filter(|s| s.path != "name")
                                .filter_map(|s| Some((s.label.clone(), text(at(&row, &s.path))?)))
                                .collect();
                            let credentials = credentials
                                .iter()
                                .map(|c| credential(f, name, c, &row, Some(&key)))
                                .collect();
                            Some(ItemAnswer {
                                key,
                                facts,
                                values: row,
                                credentials,
                            })
                        })
                        .collect();
                    ConnectionAnswer::Collection {
                        id: id.clone(),
                        path: path.clone(),
                        record_path: join(&field, path),
                        noun: noun.clone(),
                        item: item
                            .iter()
                            .map(|s| SettingAnswer {
                                value: Value::Null,
                                ..setting(f, name, s, &Value::Null, "")
                            })
                            .collect(),
                        items,
                    }
                }
            })
        })
        .collect()
}

fn checks(f: &Facts, name: &str, decl: &Decl, creds: &[CredentialAnswer]) -> Vec<CheckAnswer> {
    let instance = json!({ "instance": f.record.id });
    // A check whose `shown_if` does not hold is left out, as the old console had no button.
    decl.checks
        .iter()
        .filter(|check| check.shown(f, name))
        .flat_map(|check| match check {
            CheckD::Each {
                id,
                label,
                list,
                items,
                tool,
                keys,
                ..
            } => at(f.probes.get(list).unwrap_or(&Value::Null), items)
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let mut args = instance.clone();
                    let mut shown = label.clone();
                    let mut key = id.clone();
                    for k in keys {
                        let v = text(&item[k.as_str()])?;
                        shown = shown.replace(&format!("{{{k}}}"), &v);
                        key = format!("{key}:{v}");
                        args[k.as_str()] = json!(v);
                    }
                    Some(CheckAnswer::Read {
                        id: key,
                        label: shown,
                        read: Read {
                            op: tool.clone(),
                            args,
                        },
                        auto: true,
                    })
                })
                .collect::<Vec<_>>(),
            other => vec![one_check(f, name, decl, creds, other)],
        })
        .collect()
}

/// One read or planned check resolved.
fn one_check(
    f: &Facts,
    name: &str,
    decl: &Decl,
    creds: &[CredentialAnswer],
    check: &CheckD,
) -> CheckAnswer {
    let instance = json!({ "instance": f.record.id });
    match check {
        CheckD::Each { .. } => unreachable!("an each check is expanded by `checks`"),
        CheckD::Read {
            id, label, tool, ..
        } => CheckAnswer::Read {
            id: id.clone(),
            label: label.clone(),
            read: Read {
                op: tool.clone(),
                args: instance.clone(),
            },
            auto: false,
        },
        CheckD::Planned {
            id,
            label,
            status,
            start,
            cancel,
            facts,
            ..
        } => {
            let answer = f.probes.get(status);
            let run = answer.map(|a| &a["run"]).filter(|r| r.is_object());
            let running = run.is_some_and(|r| r["finished_ms"].is_null());
            let can_start = answer.is_some_and(|a| a["can_start"] == true);
            // A credential this check reads its state from, missing: set that first.
            let missing = decl
                .credentials()
                .zip(creds)
                .find(|(d, a)| d.status.tool == *status && a.shown && a.state == "missing")
                .map(|(d, _)| d.label.clone());
            let last = run.filter(|_| !running).map(|r| match text(&r["error"]) {
                Some(e) => (false, format!("The last run failed: {e}")),
                None => (true, "The last run finished.".to_string()),
            });
            let (state, note) = if answer.is_none() {
                ("unavailable", Some(format!("Could not read {status}.")))
            } else if running {
                ("running", None)
            } else if can_start {
                ("ready", last.map(|(_, n)| n))
            } else if let Some(label) = missing {
                let mut l = label.chars();
                let label: String = l
                    .next()
                    .map(|c| c.to_lowercase().chain(l).collect())
                    .unwrap_or_default();
                ("unavailable", Some(format!("Set the {label} first.")))
            } else if let Some((ok, n)) = last {
                (if ok { "done" } else { "failed" }, Some(n))
            } else {
                ("unavailable", Some("It cannot start yet.".to_string()))
            };
            let change_for = |id: &str| -> Value {
                match action(id).map(|a| a.change) {
                    Some(Change::DropletHealthPlan) => answer
                        .map(|a| json!({ "plan": a["plan"]["fingerprint"] }))
                        .unwrap_or(Value::Null),
                    Some(Change::DropletHealthJob) => run
                        .map(|r| json!({ "run": r["id"] }))
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                }
            };
            let start = (state == "ready")
                .then(|| write(f, start, name, None, None, change_for(start)).ok())
                .flatten();
            let cancel = cancel
                .as_ref()
                .filter(|_| running)
                .and_then(|c| write(f, c, name, None, None, change_for(c)).ok());
            CheckAnswer::Planned(Box::new(PlannedAnswer {
                id: id.clone(),
                label: label.clone(),
                state: state.to_string(),
                note,
                facts: facts
                    .iter()
                    .filter_map(|(l, p)| Some((l.clone(), text(at(answer?, p))?)))
                    .collect(),
                status: Read {
                    op: status.clone(),
                    args: instance.clone(),
                },
                start,
                cancel,
            }))
        }
    }
}

/// The pill: a problem first, then a link that lacks the capability's scope, then what the
/// declaration says needs doing ([`options::Options::attention`]), then the first credential
/// that is missing or needs something done.
fn attention(
    f: &Facts,
    name: &str,
    on: bool,
    problems: &[Problem],
    creds: &[CredentialAnswer],
) -> Option<Attention> {
    if !on {
        return None;
    }
    let pill = |tone: &str, text: String| {
        Some(Attention {
            tone: tone.to_string(),
            text,
        })
    };
    if let Some(p) = problems.first() {
        return pill("danger", p.message.clone());
    }
    if f.relink_for.iter().any(|c| c == name) {
        return pill(
            "warn",
            "Re-link the instance to allow this capability.".into(),
        );
    }
    let slotted = f.slots.get(name).is_some_and(|s| !s.is_empty());
    if f.decl(name)
        .is_some_and(|d| d.probes().iter().any(|t| f.late.contains(t)))
        || (slotted && f.late.iter().any(|t| t == SECRETS_LIST))
    {
        return pill("warn", LATE.into());
    }
    if let Some(notice) = options::declared(name)
        .and_then(|o| o.attention)
        .and_then(|n| n(f.record))
    {
        return Some(notice);
    }
    let needing: Vec<&CredentialAnswer> = creds
        .iter()
        .filter(|c| c.shown && c.state == "needs_action")
        .collect();
    if let [one] = needing.as_slice() {
        return pill("warn", one.action.clone().unwrap_or_default());
    }
    if needing.len() > 1 {
        return pill("warn", format!("{} keys need attention", needing.len()));
    }
    creds
        .iter()
        .find(|c| c.shown && c.state == "missing")
        .and_then(|c| pill("warn", format!("{} missing", c.label)))
}

/// Every credential of a resolved drawer, items' included, in order.
fn all_credentials(connections: &[ConnectionAnswer]) -> Vec<CredentialAnswer> {
    connections
        .iter()
        .flat_map(|c| match c {
            ConnectionAnswer::Credential(c) => vec![(**c).clone()],
            ConnectionAnswer::Collection { items, .. } => {
                items.iter().flat_map(|i| i.credentials.clone()).collect()
            }
        })
        .collect()
}

fn summary(f: &Facts, name: &str, decl: Option<&Decl>) -> String {
    let Some(decl) = decl else {
        return plain_summary(f.record, name);
    };
    let base = f.base(name);
    let mut parts = Vec::new();
    for s in &decl.summary {
        match s {
            SummaryD::Value { path } => parts.extend(text(at(base, path))),
            SummaryD::Rows { path, show } => {
                // The key does not matter here: a map's key is only needed as a column.
                let rows = rows_of(at(base, path), "key", at(base, path).is_object());
                for row in rows.iter().take(3) {
                    let mut line = show.clone();
                    if let Some(o) = row.as_object() {
                        for (k, v) in o {
                            line = line.replace(&format!("{{{k}}}"), &text(v).unwrap_or_default());
                        }
                    }
                    parts.push(line);
                }
                if rows.len() > 3 {
                    parts.push(format!("+{} more", rows.len() - 3));
                }
            }
            SummaryD::Count { path, noun } => {
                let n = match at(base, path) {
                    Value::Array(a) => a.len(),
                    Value::Object(o) => o.len(),
                    _ => 0,
                };
                if n > 0 {
                    parts.push(format!("{n} {noun}{}", if n == 1 { "" } else { "s" }));
                }
            }
        }
    }
    parts.join(" · ")
}

/// `value` put at dotted `path` of `v`, making objects on the way.
fn put_at(v: &mut Value, path: &str, value: Value) {
    let mut cur = v;
    for key in path.split('.').filter(|k| !k.is_empty()) {
        if !cur.is_object() {
            *cur = json!({});
        }
        cur = cur
            .as_object_mut()
            .expect("an object")
            .entry(key.to_string())
            .or_insert(Value::Null);
    }
    *cur = value;
}

/// The model catalog's choices, from `ai_agents_models`' answer: each provider (its model for
/// the slot's tier), then each `provider/model` it lists.
pub fn model_choices(answer: &Value) -> Vec<ChoiceAnswer> {
    let mut out: Vec<ChoiceAnswer> = Vec::new();
    let mut add = |value: String, label: String| {
        if !out.iter().any(|c| c.value == value) {
            out.push(ChoiceAnswer::plain(value.clone(), label, json!(value)));
        }
    };
    for (provider, tiers) in answer["tiers"].as_object().into_iter().flatten() {
        add(provider.clone(), format!("{provider} (the slot's tier)"));
        let named = ["top", "middle", "small"]
            .iter()
            .filter_map(|t| tiers[*t].as_str());
        let other = tiers["other"].as_array().into_iter().flatten();
        for model in named.chain(other.filter_map(Value::as_str)) {
            let v = format!("{provider}/{model}");
            add(v.clone(), v);
        }
    }
    out
}

/// The drawer's saved groups for capability `name`: each setting's value from the group's read,
/// and the write that saves it. A home-only group is left out elsewhere.
fn saves(f: &Facts, name: &str, decl: &Decl) -> Vec<options::SaveAnswer> {
    let home = catalogue::is_home(f.record);
    decl.saved()
        .filter(|g| home || !g.home)
        .map(|g| {
            let answer = f.probes.get(&g.read);
            let mut base = json!({});
            if let Some(a) = answer {
                for s in &g.settings {
                    let mut v = at(a, g.source_of(&s.path)).clone();
                    // A whole number is edited as text.
                    if g.into == options::SaveInto::Numbers
                        && let Value::Number(n) = &v
                    {
                        v = Value::String(n.to_string());
                    }
                    if !v.is_null() {
                        put_at(&mut base, &s.path, v);
                    }
                }
            }
            let settings: Vec<SettingAnswer> = g
                .settings
                .iter()
                .map(|s| SettingAnswer {
                    record_path: String::new(),
                    ..setting(f, name, s, &base, "")
                })
                .collect();
            let save = answer.and_then(|_| {
                let a = action(&g.action)?;
                let target = match a.target {
                    // The one toggle's current value; the client puts the chosen one.
                    Target::Switch => {
                        let on = settings.first().is_some_and(|s| s.value == json!(true));
                        json!(if on { "on" } else { "off" })
                    }
                    _ => {
                        write(f, &g.action, name, None, None, Value::Null)
                            .ok()?
                            .target
                    }
                };
                Some(Write {
                    action: a.id.to_string(),
                    title: a.title.to_string(),
                    destructive: a.destructive,
                    target,
                    change: Value::Null,
                })
            });
            options::SaveAnswer {
                id: g.id.clone(),
                label: g.label.clone(),
                hint: g.hint.clone(),
                into: g.into,
                settings,
                unavailable: save
                    .is_none()
                    .then(|| format!("{} could not be read.", g.label)),
                save,
            }
        })
        .collect()
}

/// `capability_options` for capability `name`, from `f`.
pub fn drawer(f: &Facts, name: &str) -> Result<Drawer, String> {
    if !known(name) && !f.remote.contains_key(name) {
        return Err(format!("there is no capability {name}"));
    }
    let record = f.record;
    let decl = f.decl(name);
    let on = f.on(name);
    let on_kind = decl
        .as_ref()
        .map_or_else(|| catalogue::on_of(name), |d| d.on);
    let read_only = read_only(record, name);
    let field = catalogue::field_of(name);
    let base = f.base(name);
    let settings: Vec<SettingAnswer> = decl
        .iter()
        .flat_map(|d| &d.settings)
        .map(|s| setting(f, name, s, base, &field))
        .collect();
    let standing = standing(f, name);
    let mut connections = decl
        .as_ref()
        .map(|d| connections(f, name, d))
        .unwrap_or_default();
    connections.extend(
        standing
            .iter()
            .cloned()
            .map(|c| ConnectionAnswer::Credential(Box::new(c))),
    );
    let top: Vec<CredentialAnswer> = connections
        .iter()
        .filter_map(|c| match c {
            ConnectionAnswer::Credential(c) => Some((**c).clone()),
            _ => None,
        })
        .collect();
    let checks = decl
        .as_ref()
        .map(|d| checks(f, name, d, &top))
        .unwrap_or_default();
    let problems: Vec<Problem> = options::declared(name)
        .filter(|_| on)
        .map(|o| options::problems_of(record, &f.json, name, o))
        .unwrap_or_default();
    let creds = all_credentials(&connections);
    let attention = attention(f, name, on, &problems, &creds);
    let also = also_removes(f, name);
    let always = catalogue::find(name).is_some_and(|e| e.always);
    let danger = Danger {
        can_disable: on && !read_only && !always,
        effect: effect(f, name, decl.as_ref(), &also),
        also_remove_fields: also.iter().map(|d| catalogue::field_of(d)).collect(),
        also_removes: also,
    };
    let save = (!read_only)
        .then(|| write(f, "instance-put", name, None, None, Value::Null).ok())
        .flatten();
    let mut reads = vec![DRAWER.to_string()];
    let saves = decl.as_ref().map(|d| saves(f, name, d)).unwrap_or_default();
    let mut writes: Vec<String> = save.iter().map(|w| w.action.clone()).collect();
    if let Some(d) = &decl {
        reads.extend(d.saved_reads(catalogue::is_home(record)));
    }
    writes.extend(
        saves
            .iter()
            .filter_map(|g| g.save.as_ref())
            .map(|w| w.action.clone()),
    );
    if f.slots.get(name).is_some_and(|s| !s.is_empty()) {
        reads.push(SECRETS_LIST.to_string());
        writes.push(SECRET_SET.to_string());
    }
    if let Some(d) = &decl {
        for c in d.credentials() {
            reads.push(c.status.tool.clone());
            reads.extend(c.verify.clone());
            writes.push(c.set.clone());
            // A compute key whose slot is still empty is set through its store write instead:
            // declared too, or the console drops the click.
            writes.extend(store_action(&c.set).map(str::to_string));
        }
        reads.extend(d.answer_reads());
        for check in d.checks.iter().filter(|c| c.shown(f, name)) {
            match check {
                CheckD::Read { tool, .. } => reads.push(tool.clone()),
                CheckD::Each { list, tool, .. } => {
                    reads.push(list.clone());
                    reads.push(tool.clone());
                }
                CheckD::Planned {
                    status,
                    start,
                    cancel,
                    ..
                } => {
                    reads.push(status.clone());
                    writes.push(start.clone());
                    writes.extend(cancel.clone());
                }
            }
        }
    }
    Ok(Drawer {
        instance: record.id.clone(),
        capability: name.to_string(),
        title: title(name),
        about: about(name),
        declared: decl.is_some(),
        on,
        on_kind,
        enable: match on_kind {
            On::State => json!({ "state": "enabled" }),
            On::Entry => json!({}),
            On::NonEmpty => Value::Null,
        },
        read_only,
        version: record.version,
        field,
        facts: header(record, name),
        attention,
        settings,
        connections,
        checks,
        danger,
        problems,
        save,
        saves,
        reads: dedup(reads),
        writes: dedup(writes),
    })
}

/// `capabilities_options`, from `f`: one row for each capability [`names`] lists.
pub fn list(f: &Facts) -> List {
    let record = f.record;
    let capabilities = names()
        .into_iter()
        .chain(f.remote.keys().map(String::as_str).filter(|n| !known(n)))
        .map(|name| {
            let decl = f.decl(name);
            let on = f.on(name);
            let read_only = read_only(record, name);
            let needs: Vec<Need> = catalogue::needs(record, &f.json, name);
            let problems: Vec<Problem> = options::declared(name)
                .filter(|_| on)
                .map(|o| options::problems_of(record, &f.json, name, o))
                .unwrap_or_default();
            let mut creds = decl
                .as_ref()
                .map(|d| all_credentials(&connections(f, name, d)))
                .unwrap_or_default();
            creds.extend(standing(f, name));
            let always = catalogue::find(name).is_some_and(|e| e.always);
            Row {
                name: name.to_string(),
                title: title(name),
                about: about(name),
                adds: adds(f, name),
                enablement: enablement(name),
                on,
                declared: decl.is_some(),
                read_only,
                summary: if on {
                    summary(f, name, decl.as_ref())
                } else {
                    String::new()
                },
                attention: attention(f, name, on, &problems, &creds),
                can_enable: !on && !read_only && needs.is_empty(),
                can_disable: on && !read_only && !always,
                also_removes: also_removes(f, name),
                needs,
            }
        })
        .collect();
    List {
        instance: record.id.clone(),
        version: record.version,
        capabilities,
    }
}

/// Federation's peers, from `instances_list`'s answer: the instances `record` may federate
/// with (home with the linked ones, a linked one with home), each labelled by its title.
pub fn peers(record: &Instance, listed: &Value) -> Vec<ChoiceAnswer> {
    let home = catalogue::is_home(record);
    listed
        .as_array()
        .or_else(|| listed["instances"].as_array())
        .into_iter()
        .flatten()
        .filter(|i| {
            let kind = i["account"]["kind"].as_str();
            if home {
                kind == Some("linked")
            } else {
                kind == Some("home")
            }
        })
        .filter_map(|i| {
            let id = i["id"].as_str().filter(|id| *id != record.id)?;
            let label = match i["title"].as_str() {
                Some(t) if !t.is_empty() && t != id => format!("{t} ({id})"),
                _ => id.to_string(),
            };
            Some(ChoiceAnswer::plain(id, label, json!(id)))
        })
        .collect()
}

/// Jobs' audit bucket choice, from `app_jobs_audit_plan`'s answer `{bucket, action}`: the one
/// bucket it reviews, to create or to reuse, whose choice adds `jobs_audit` to the
/// `instance-put` change.
pub fn audit_choices(plan: &Value) -> Vec<ChoiceAnswer> {
    let (Some(bucket), Some(action)) = (plan["bucket"].as_str(), plan["action"].as_str()) else {
        return Vec::new();
    };
    let label = match action {
        "create" => format!("Create a private bucket, {bucket}"),
        "reuse" => format!("Reuse the existing private bucket, {bucket}"),
        "after_incumbent_review" => {
            format!("Plan private audit bucket {bucket} after incumbent re-review")
        }
        _ => return Vec::new(),
    };
    vec![ChoiceAnswer {
        change: (action != "after_incumbent_review").then(|| json!({ "jobs_audit": action })),
        ..ChoiceAnswer::plain(bucket, label, json!(bucket))
    }]
}

// ---------------------------------------------------------------------------------------------
// The I/O: what the two reads gather before resolving.
// ---------------------------------------------------------------------------------------------

mod io {
    use super::*;
    use crate::{Context, dispatch_checked};
    use futures_util::future::{join, join_all, join4};
    use std::future::Future;
    use worker::{Error, Result};

    fn bad(why: impl Into<String>) -> Error {
        Error::RustError(why.into())
    }

    /// Runs read `tool` for `record` as the caller, as `/app/op` would: bound to the record
    /// (on the instance's scope when its record registers the tool), then checked.
    async fn probe(cx: &Context<'_>, record: &Instance, tool: &str) -> Option<Value> {
        let args = json!({ "instance": record.id });
        if !super::super::ops::allowed(tool, &args) {
            return None;
        }
        let scope = crate::instances::tools::Scope::new(record).ok()?;
        let answer = if scope.bind(tool, &args).is_ok() {
            let scoped = Context {
                instance: Some(&scope),
                ..*cx
            };
            dispatch_checked(&scoped, tool, &args).await
        } else {
            let args = if super::super::ops::INSTANCE_OPS.contains(&tool) {
                crate::instances::tools::bind_global(&record.id, Some(record), tool, &args).ok()?
            } else {
                args
            };
            dispatch_checked(cx, tool, &args).await
        };
        answer.ok()
    }

    /// Runs a saved group's read `tool` (no arguments) as the caller, as `/app/op` would: the
    /// console's own `app_land_approval` after its viewer check on home, any other through the
    /// checked dispatch.
    async fn saved_read(cx: &Context<'_>, tool: &str) -> Option<Value> {
        let args = json!({});
        if !super::super::ops::allowed(tool, &args) {
            return None;
        }
        match tool {
            super::super::ops::LAND_APPROVAL => {
                let caller = cx.caller?;
                crate::membership::require(
                    cx.env,
                    &caller.user,
                    None,
                    crate::membership::Role::Viewer,
                )
                .await
                .ok()?;
                crate::land::approval(cx.env).await.ok()
            }
            _ => dispatch_checked(cx, tool, &args).await.ok(),
        }
    }

    /// The hosted capabilities' console sections, their secret slots (on home, whose Secrets
    /// Store `secret-set` writes), and the checked declarations of those with no `DECLARED`
    /// line (a remote Worker's).
    fn hosted(cx: &Context<'_>, f: &mut Facts<'_>) {
        let home = catalogue::is_home(f.record);
        for c in cx.hosted.capabilities {
            let name = c.name();
            if home {
                let slots: Vec<SlotD> = c
                    .secrets()
                    .into_iter()
                    .map(|s| SlotD {
                        name: s.name,
                        scopes: s.scopes.iter().map(|x| x.to_string()).collect(),
                    })
                    .collect();
                if !slots.is_empty() {
                    f.slots.entry(name.to_string()).or_default().extend(slots);
                }
            }
            let sections: Vec<String> = c
                .sections()
                .iter()
                .map(|s| {
                    let area =
                        crate::console::sections::area_named(s.area).map_or(s.area, |a| a.title);
                    format!("{area} › {}", s.title)
                })
                .collect();
            if !sections.is_empty() {
                f.sections
                    .entry(name.to_string())
                    .or_default()
                    .extend(sections);
            }
            if options::declared(name).is_none()
                && let Some(sent) = c.options()
                && let Ok(decl) = serde_json::from_value::<Decl>(sent)
            {
                f.remote.insert(name.to_string(), decl);
            }
        }
    }

    /// Gathers what the declarations of `names` need: their probes, choice sources, the
    /// credentials' expiry and the link's missing scopes. `host` is the console's, which
    /// Jobs' audit plan reads the link with; it is read for one drawer only.
    pub async fn gather(cx: &Context<'_>, f: &mut Facts<'_>, names: &[&str], host: &str) {
        hosted(cx, f);
        let record = f.record;
        let wanted: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| f.on(n) || names.len() == 1)
            .collect();
        let decls: Vec<Decl> = wanted.iter().filter_map(|n| f.decl(n)).collect();
        let slotted = wanted
            .iter()
            .any(|n| f.slots.get(*n).is_some_and(|s| !s.is_empty()));
        let mut probes = dedup(decls.iter().flat_map(Decl::probes).collect());
        if slotted && !probes.iter().any(|p| p == SECRETS_LIST) {
            probes.push(SECRETS_LIST.to_string());
        }
        // Every live lookup runs at once, each in its own time box: one slow account (a
        // linked Secrets Store, a provider's API) answers its own rows "couldn't check" and
        // cannot push the list past the console's deadline.
        let one = names.len() == 1;
        let home = catalogue::is_home(record);
        let saved: Vec<String> = if one {
            dedup(decls.iter().flat_map(|d| d.saved_reads(home)).collect())
        } else {
            Vec::new()
        };
        let sources = dedup(decls.iter().flat_map(Decl::sources).collect());
        let wants = |s: &str| sources.iter().any(|x| x == s) && !f.sources.contains_key(s);
        let expiring = slotted || decls.iter().any(|d| d.credentials().next().is_some());
        let probed = join_all(probes.iter().map(|t| boxed(probe(cx, record, t))));
        let saved_reads = join_all(saved.iter().map(|t| boxed(saved_read(cx, t))));
        let expiry = async {
            if expiring {
                boxed(async {
                    dispatch_checked(cx, "credentials_expiry", &json!({}))
                        .await
                        .ok()
                })
                .await
            } else {
                Ok(None)
            }
        };
        let instances = async {
            if wants("instances") {
                boxed(async {
                    dispatch_checked(cx, "instances_list", &json!({}))
                        .await
                        .ok()
                })
                .await
            } else {
                Ok(None)
            }
        };
        let people = async {
            if wants("members") {
                boxed(members(cx, record)).await
            } else {
                Ok(None)
            }
        };
        let link = async {
            if home {
                Ok(None)
            } else {
                boxed(async { crate::linked::link(cx.env, &record.id).await.ok().flatten() }).await
            }
        };
        let ((probed, saved_reads), (expiry, instances, people, link)) = join(
            join(probed, saved_reads),
            join4(expiry, instances, people, link),
        )
        .await;
        for (tool, answer) in probes
            .iter()
            .zip(probed)
            .chain(saved.iter().zip(saved_reads))
        {
            match answer {
                Ok(Some(answer)) => {
                    f.probes.insert(tool.clone(), answer);
                }
                Ok(None) => {}
                Err(Late) => f.late.push(tool.clone()),
            }
        }
        match expiry {
            Ok(v) => f.expiry = v.unwrap_or(Value::Null),
            Err(Late) => f.late.push("credentials_expiry".into()),
        }
        if let Ok(Some(link)) = link {
            f.relink_for = crate::linked::relink_for(link.scope.as_deref())
                .into_iter()
                .map(str::to_string)
                .collect();
        }
        let mut instances = Some(instances);
        let mut people = Some(people);
        for src in sources {
            if f.sources.contains_key(&src) {
                continue;
            }
            let found = match src.as_str() {
                "instances" => match instances.take() {
                    Some(Ok(v)) => v.map(|v| peers(record, &v)),
                    _ => {
                        f.unavailable.insert(src.clone(), LATE.into());
                        None
                    }
                },
                "members" => match people.take() {
                    Some(Ok(v)) => v,
                    _ => {
                        f.unavailable.insert(src.clone(), LATE.into());
                        None
                    }
                },
                "models" => f.probes.get("ai_agents_models").map(model_choices),
                // Only a linked instance has a Jobs audit bucket (`jobs_audit`'s rule).
                "jobs_audit_buckets" if home => {
                    f.inapplicable.push(src.clone());
                    f.unavailable.insert(
                        src.clone(),
                        "Only a linked instance has a Jobs audit bucket.".into(),
                    );
                    None
                }
                // As `app_jobs_audit_plan`: an operator of the instance, for one drawer.
                "jobs_audit_buckets" if one => {
                    let operator = match cx.caller {
                        Some(caller) => crate::membership::require(
                            cx.env,
                            &caller.user,
                            Some(&record.id),
                            crate::membership::Role::Operator,
                        )
                        .await
                        .is_ok(),
                        None => false,
                    };
                    if !operator {
                        f.unavailable.insert(
                            src.clone(),
                            "Only an operator of the instance can choose its audit bucket.".into(),
                        );
                        None
                    } else {
                        match boxed(async {
                            Some(crate::jobs_audit::configuration_plan(cx.env, host, record).await)
                        })
                        .await
                        {
                            Ok(Some(Ok(plan))) => Some(audit_choices(&plan)),
                            Ok(Some(Err(e))) => {
                                f.unavailable
                                    .insert(src.clone(), format!("Nothing to choose: {e}"));
                                None
                            }
                            _ => {
                                f.unavailable.insert(src.clone(), LATE.into());
                                None
                            }
                        }
                    }
                }
                _ => None,
            };
            f.sources.insert(src, found.unwrap_or_default());
        }
    }

    /// A lookup that ran out of its time box.
    struct Late;

    /// `work`, or [`Late`] once [`LOOKUP_MS`] have passed.
    async fn boxed<T>(
        work: impl Future<Output = Option<T>>,
    ) -> std::result::Result<Option<T>, Late> {
        let wait = worker::Delay::from(std::time::Duration::from_millis(LOOKUP_MS));
        futures_util::pin_mut!(work);
        futures_util::pin_mut!(wait);
        match futures_util::future::select(work, wait).await {
            futures_util::future::Either::Left((done, _)) => Ok(done),
            futures_util::future::Either::Right(_) => Err(Late),
        }
    }

    /// The instance's members, as `app_federation_people` answers them: only to a person who
    /// may manage the instance.
    async fn members(cx: &Context<'_>, record: &Instance) -> Option<Vec<ChoiceAnswer>> {
        let caller = cx.caller?;
        crate::membership::access(cx.env, &caller.user.id)
            .await
            .ok()?
            .may_manage(&record.id)
            .ok()?;
        let v = crate::users::directory(cx.env, "members.list", json!({ "instance": record.id }))
            .await
            .ok()?;
        Some(
            v["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    let id = m["id"].as_str()?;
                    Some(ChoiceAnswer::plain(
                        id,
                        m["name"].as_str().unwrap_or(id),
                        json!(id),
                    ))
                })
                .collect(),
        )
    }

    async fn record(cx: &Context<'_>, args: &Value) -> Result<Instance> {
        let id = args["instance"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| bad("`instance` is required"))?;
        crate::instances::one(cx.env, id)
            .await?
            .ok_or_else(|| bad(format!("there is no approved instance {id}")))
    }

    /// `capability_options {instance, capability}`; `host` is the console's.
    pub async fn capability_options(cx: &Context<'_>, args: &Value, host: &str) -> Result<Value> {
        let record = record(cx, args).await?;
        let name = args["capability"]
            .as_str()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| bad("`capability` is required"))?;
        let mut f = Facts::new(&record);
        gather(cx, &mut f, &[name], host).await;
        Ok(crate::to_value(drawer(&f, name).map_err(bad)?))
    }

    /// `capabilities_options {instance}`.
    pub async fn capabilities_options(cx: &Context<'_>, args: &Value, host: &str) -> Result<Value> {
        let record = record(cx, args).await?;
        let mut f = Facts::new(&record);
        let names = names();
        gather(cx, &mut f, &names, host).await;
        Ok(crate::to_value(list(&f)))
    }
}

pub use io::{capabilities_options, capability_options, gather};
