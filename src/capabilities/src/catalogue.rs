//! The capability catalogue (docs/plans/capability-scoping.md): for each capability a hosting
//! Worker runs for an instance, where it may run (its [`Placement`]), what its data is about
//! (its [`Scope`]) and which instances may enable it (its [`Availability`]). Every console view
//! comes from a capability enabled on the selected instance: [`hosted_enabled`] says which of
//! the hosted capabilities are, and `console_manifest` shows only their views. An instance
//! record lists the catalogue capabilities it enables in `capabilities`, checked by
//! [`problems`]; each sits in the record at its entry's `field` (docs/plans/record-reshape.md).
//! The capabilities a record enables by its own profile fields (publishing, source, CI,
//! Metrics) are `instances::tools::CAPABILITIES`. Pure: no I/O.

use serde::{Deserialize, Serialize};

use crate::console::options::On;
use crate::instances::record::{AccountRef, Instance};

/// Where a capability runs for an instance.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// Inside the Worker that already serves the instance: `pigeon-platform` on home.
    Inline,
    /// In a Worker of its own, behind a Service Binding.
    OwnWorker,
}

impl Placement {
    /// As a record and the console write it: `inline` or `own_worker`.
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Inline => "inline",
            Placement::OwnWorker => "own_worker",
        }
    }
}

/// What a capability's data is about.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// One instance: its secrets, its spend, its runs.
    Instance,
    /// The platform as a whole: every instance, every person.
    Platform,
}

/// Which instances may enable a capability.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// Any instance.
    Any,
    /// Only the home instance, the one the platform runs in.
    HomeOnly,
}

/// One capability of the catalogue.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The capability's name, as its hosted `Capability::name`, the console manifest and an
    /// instance record's `capabilities` give it.
    pub name: &'static str,
    /// The placements it offers. More than one means an instance may choose.
    pub placements: &'static [Placement],
    /// Where it runs on the home instance today.
    pub home: Placement,
    /// The Worker it runs in on home when that is a Worker of its own.
    pub home_worker: Option<&'static str>,
    pub scope: Scope,
    pub availability: Availability,
    /// The capabilities it needs enabled beside it.
    pub requires: &'static [&'static str],
    /// Whether a linked instance's record may enable it yet. M4 turns it on one capability at a
    /// time, each with what the instance's Worker needs to serve it and the scopes it needs.
    pub linked: bool,
    /// Whether every instance it is available to has it, so a record never lists it:
    /// `instances`, whose record, plan and apply every instance needs, and the platform's own
    /// home-only capabilities (`users`, `land`, `approvals`, `policy`, …), always on on home
    /// (docs/plans/platform-capabilities.md).
    pub always: bool,
    /// Whether even home must list this capability in its approved record.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub opt_in: bool,
    /// Where its settings sit in an instance record (docs/plans/record-reshape.md), such as
    /// `data.email`; `None`: at `capabilities.<name>`. `instances::layout` reads and writes the
    /// record by it, and the console finds a capability's settings by it.
    pub field: Option<&'static str>,
    /// What it does, in a few words, for the console's Capabilities view.
    pub about: &'static str,
}

/// How a capability comes to be on, as `capabilities_versions` answers it (`default`).
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Enablement {
    /// On wherever it is available, never listed in a record (`always`).
    Always,
    /// On home without being listed; a linked instance's record lists it, where `linked`.
    On,
    /// Listed in the record even on home (`opt_in`).
    OptIn,
}

impl Entry {
    /// Whether an instance may choose where it runs.
    pub fn offers_choice(&self) -> bool {
        self.placements.len() > 1
    }

    /// How it comes to be on: always, on by default, or opt-in.
    pub fn enablement(&self) -> Enablement {
        if self.always {
            Enablement::Always
        } else if self.opt_in {
            Enablement::OptIn
        } else {
            Enablement::On
        }
    }
}

const INLINE: &[Placement] = &[Placement::Inline];
const EITHER: &[Placement] = &[Placement::Inline, Placement::OwnWorker];

/// An instance-scoped capability any instance may have, run inline, needing nothing beside it,
/// not yet on linked instances: what each entry differs from.
const BASE: Entry = Entry {
    name: "",
    placements: INLINE,
    home: Placement::Inline,
    home_worker: None,
    scope: Scope::Instance,
    availability: Availability::Any,
    requires: &[],
    linked: false,
    always: false,
    opt_in: false,
    field: None,
    about: "",
};

/// One that runs inline or in its own Worker, and on home runs in `worker`.
const fn own(name: &'static str, worker: &'static str, about: &'static str) -> Entry {
    Entry {
        name,
        placements: EITHER,
        home: Placement::OwnWorker,
        home_worker: Some(worker),
        about,
        ..BASE
    }
}

/// One about the platform as a whole, which only home has, and always: served inline by the
/// platform Worker, never listed in a record, shown read-only
/// (docs/plans/platform-capabilities.md).
const fn platform(name: &'static str, about: &'static str) -> Entry {
    Entry {
        name,
        scope: Scope::Platform,
        availability: Availability::HomeOnly,
        always: true,
        about,
        ..BASE
    }
}

/// Every catalogued capability. A hosted capability missing here is treated as home-only.
pub const CATALOGUE: &[Entry] = &[
    // Sessions › Live and Compare.
    own(
        "ai-agents",
        "pigeon-ai-agents",
        "Run and follow coding-agent sessions",
    ),
    // Metrics › Workers, and on home Cost › 7 days, Today and 30 days: both shown only when the
    // record's own `observability` is enabled. Not `linked`: a linked instance's Cost would be its
    // own account's spend, and Cloudflare offers no Billing OAuth scope to read it (M4 step 3,
    // deferred; docs/plans/capability-scoping.md says what would build it).
    Entry {
        name: "observability",
        about: "Read Worker metrics, errors and cost",
        ..BASE
    },
    // Access › Secrets. On a linked instance (M4, step 2) its own account's Secrets Store,
    // which needs the link's `secrets-store.write` (`linked::CAPABILITY_SCOPES`).
    Entry {
        name: "secrets",
        linked: true,
        about: "List and request secrets in the instance's Secrets Store",
        ..BASE
    },
    // Access › Tokens: issuing, listing and revoking proxy credentials, which core serves. The
    // proxies those credentials reach, `/git/` and `/cf/` on the proxy host, are served by the
    // proxy Worker, `pigeon-proxy`, and are not this capability.
    Entry {
        name: "proxy",
        requires: &["secrets"],
        about: "Issue and revoke the git and Cloudflare proxy credentials",
        ..BASE
    },
    // Cloud Gateway setup status runs inline on core.
    Entry {
        linked: true,
        opt_in: true,
        name: crate::cloud_scope::NAME,
        field: Some("cloud.gateway"),
        placements: &[Placement::Inline, Placement::OwnWorker],
        about: "Reach cloud providers through the Cloud Gateway",
        ..BASE
    },
    // DigitalOcean connection management is served inline on core.
    Entry {
        name: crate::digitalocean::NAME,
        field: Some("cloud.digitalocean"),
        linked: true,
        opt_in: true,
        requires: &[crate::cloud_scope::NAME],
        about: "Connect a DigitalOcean team: Droplets and Spaces",
        ..BASE
    },
    Entry {
        name: crate::federation::NAME,
        field: Some("instance.mcp-federation"),
        linked: true,
        opt_in: true,
        about: "Share approved read tools with peer instances",
        ..BASE
    },
    // Jobs › Runs reads instance-owned job history in core.
    Entry {
        name: JOBS,
        field: Some("jobs"),
        linked: true,
        opt_in: true,
        about: "Read the history of jobs run for the instance",
        ..BASE
    },
    // Platform › Models.
    own(
        "models",
        "pigeon-model-gateway",
        "Call models through the model gateway",
    ),
    // Instances › All instances, Platform › Endpoints, and creating and linking instances.
    platform(MULTI_INSTANCE, "List, create, link and retire instances"),
    // Access › People and Apps. Identity stays platform-level; per-instance membership is a
    // later phase.
    platform("users", "People, their passkeys and apps"),
    // The platform's other home-only capabilities (docs/plans/platform-capabilities.md). Each is
    // always on on home and never listed in a record: none has a setting, and a record entry
    // would let a record turn off a gate the platform's safety rests on (`approvals`, `policy`,
    // `land`).
    // Pigeon's public site at the apex (`site_publish`). An instance's own sites are its
    // record's `site.publishing`, served by `pigeon-sites`.
    platform("site", "Publish pigeon's public site"),
    // `source_mirror`: the source repository in Artifacts, mirrored to GitHub.
    platform("mirror", "Mirror the source repository to GitHub"),
    platform("github", "The platform's GitHub App and its installations"),
    // Landings move the source repository's `main` and deploy what they change.
    platform("land", "Land branches on main and deploy them"),
    platform("changelog", "The changelog of main"),
    // `.pigeon/policy.toml`, read on every call; only the person changes it.
    platform("policy", "Check a request against the policy"),
    // What waits for the person's passkey, on every instance.
    platform("approvals", "What waits for the person's passkey"),
    // App Store Connect, iOS releases and APNs for the platform's own app.
    platform("apple", "The iOS app: App Store, releases and push"),
    // Linking instances to their own Cloudflare accounts, and checking each link.
    platform("linked", "Link instances to their own Cloudflare accounts"),
    // Platform › Architecture: the selected instance's own setup; on home the platform's. On a
    // linked instance (M4, step 1) it reads only the record and what the platform serves for
    // it, so it needs no linked-account scope.
    Entry {
        name: "architecture",
        linked: true,
        about: "Draw and check the instance's setup",
        ..BASE
    },
    // No views of its own: every instance's record, `console_manifest`, plan, apply and retire.
    Entry {
        name: "instances",
        linked: true,
        always: true,
        about: "The instance's record, plan and apply",
        ..BASE
    },
    // The instance's unified data store, lite tier (docs/plans/email.md): bucket, D1 and data
    // Worker `{instance}-data`, `pigeon-data` on home, made by an instance plan, never by a
    // landing. Opt-in even on home. A linked instance chooses (docs/plans/linked-data.md):
    // `own_worker` (the default) or `inline` in its own Worker; it needs no zone.
    Entry {
        name: crate::data_store::NAME,
        field: Some("data"),
        placements: EITHER,
        home: Placement::OwnWorker,
        home_worker: Some("pigeon-data"),
        linked: true,
        opt_in: true,
        about: "The instance's data store, and reading external storage",
        ..BASE
    },
    // Data ingest is opt-in and writes to the instance's data store.
    Entry {
        name: crate::ingest::NAME,
        field: Some("data.ingest"),
        linked: true,
        requires: &[crate::data_store::NAME],
        opt_in: true,
        about: "Import external storage into the data store",
        ..BASE
    },
    // Historical IMAP import is a write-only route on the approved instance's Data Worker.
    Entry {
        name: crate::data_store::MAIL_IMPORT,
        field: Some("data.email_import"),
        placements: EITHER,
        home: Placement::OwnWorker,
        home_worker: Some("pigeon-data"),
        requires: &[crate::data_store::NAME],
        linked: true,
        opt_in: true,
        about: "Import historical mail from a read-only IMAP client",
        ..BASE
    },
    // `data-email` (record field `data.email`; `email` before docs/plans/record-reshape.md).
    // Email › Mailboxes (docs/plans/email.md): mail received through the zone's catch-all into
    // the data store, so it needs `data` and a zone, and runs in the Worker that runs the store.
    // Opt-in even on home.
    Entry {
        name: crate::email::NAME,
        field: Some("data.email"),
        placements: EITHER,
        home: Placement::OwnWorker,
        home_worker: Some("pigeon-data"),
        requires: &[crate::data_store::NAME],
        linked: true,
        opt_in: true,
        about: "Receive the zone's mail into the data store",
        ..BASE
    },
    // No views of its own: the record's `network.redirects`, answered by the instance's own
    // site Worker (docs/plans/redirects.md). Set by that field, never listed in `capabilities`.
    Entry {
        name: "redirects",
        linked: true,
        about: "Redirect hosts to other addresses",
        ..BASE
    },
];

/// The hosted capabilities that are internal plumbing rather than something a person uses:
/// request dispatch, the Worker split, versioning, the console itself, passkeys, OAuth, the
/// public host. Each is still a declared component in `capabilities_versions`,
/// marked `plumbing`, so the console can tuck it away instead of listing it beside the
/// capabilities a person enables or works with.
pub const PLUMBING: &[&str] = &[
    "dispatch",
    "split",
    "versioning",
    "console",
    "passkeys",
    "oauth",
    "public_host",
];

/// Whether the hosted capability or component `name` is internal plumbing ([`PLUMBING`]).
pub fn is_plumbing(name: &str) -> bool {
    PLUMBING.contains(&name)
}

/// The capability that works across instances: split out of `instances` (M2).
pub const MULTI_INSTANCE: &str = "multi-instance";

/// Read-only history of jobs that ran for an instance.
pub const JOBS: &str = "jobs";

/// The catalogue's entry for `name`, if it has one.
pub fn find(name: &str) -> Option<&'static Entry> {
    CATALOGUE.iter().find(|e| e.name == name)
}

/// Whether `record` is the home account's instance: the one the platform runs in.
pub fn is_home(record: &Instance) -> bool {
    record.account == AccountRef::Home
}

/// Whether hosted capability `name` is enabled on `record`, so its views show in that
/// instance's console. The home instance runs the platform, so every hosted capability
/// is enabled there except catalogued opt-in capabilities. Linked instances have the capabilities
/// every instance has and the linked capabilities their records list.
pub fn hosted_enabled(record: &Instance, name: &str) -> bool {
    let home = is_home(record);
    match find(name) {
        None => home,
        Some(e) if e.availability == Availability::HomeOnly => home,
        Some(e) if home => !e.opt_in || record.capabilities.contains_key(name),
        Some(e) => e.always || (e.linked && record.capabilities.contains_key(name)),
    }
}

/// The placements a linked instance's record may give a capability: `own_worker` beside
/// `inline` only where the entry offers it and there is a build of its Worker for a linked
/// account (`instances::plan::LINKED_WORKERS`, M5). There is none yet but the data Worker's,
/// which the data plan uploads (docs/plans/linked-data.md), so `data` and `email` may choose
/// and every other entry is `inline` alone (docs/plans/capability-scoping.md, M5).
pub fn linked_placements(entry: &Entry) -> &'static [Placement] {
    let built = crate::data_store::planned_apart(entry.name)
        || crate::instances::plan::LINKED_WORKERS
            .iter()
            .any(|w| w.capability == entry.name);
    if built && entry.placements.contains(&Placement::OwnWorker) {
        EITHER
    } else {
        INLINE
    }
}

/// Where capability `name` runs for `record`, and in which Worker when that is one of its own:
/// on home what is deployed (the catalogue's `home` and `home_worker`; the record cannot move
/// it); on a linked instance what its record says, `inline` unless set, inside the instance's
/// own Worker. Cloud Gateway's linked setup status is served in core. `None` for a name
/// the catalogue does not list.
pub fn placement(record: &Instance, name: &str) -> Option<(Placement, Option<String>)> {
    let e = find(name)?;
    if is_home(record) {
        return Some((e.home, e.home_worker.map(str::to_string)));
    }
    if crate::data_store::planned_apart(name) {
        return Some((
            crate::data_store::placement(record),
            crate::data_store::worker(record),
        ));
    }
    let p = record
        .capabilities
        .get(name)
        .and_then(|s| s.placement)
        .unwrap_or(Placement::Inline);
    Some(match p {
        Placement::Inline
            if matches!(
                name,
                crate::cloud_scope::NAME
                    | crate::digitalocean::NAME
                    | crate::federation::NAME
                    | crate::ingest::NAME
                    | JOBS
            ) =>
        {
            (p, Some("pigeon-platform".into()))
        }
        Placement::Inline => (p, record.worker.clone()),
        Placement::OwnWorker => (p, Some(own_worker_name(&record.id, name))),
    })
}

/// Where each catalogue capability enabled on `record` runs, for the console's Capabilities
/// view: `{name: {placement, worker, read_only, choices}}`. On home every entry, read-only
/// (what is deployed); on a linked instance the ones every instance has and those its record
/// lists, with the placements its record may give each (`inline` alone today).
pub fn placements(record: &Instance) -> serde_json::Value {
    let home = is_home(record);
    let mut out = serde_json::Map::new();
    for e in CATALOGUE {
        if !hosted_enabled(record, e.name) {
            continue;
        }
        if let Some((p, worker)) = placement(record, e.name) {
            out.insert(
                e.name.to_string(),
                serde_json::json!({
                    "placement": p,
                    "worker": worker,
                    "read_only": home,
                    "choices": if home { &[][..] } else { linked_placements(e) },
                }),
            );
        }
    }
    serde_json::Value::Object(out)
}

/// The name of capability `name`'s own Worker in instance `id`'s linked account:
/// `<instance>-<capability>`, with any `/` of the id as `-` (M5).
pub fn own_worker_name(id: &str, name: &str) -> String {
    format!("{}-{name}", id.replace('/', "-"))
}

/// What is wrong with `name`'s `placement` on `record`: one the catalogue does not offer; on
/// home, any but what is deployed (read-only); on a linked instance, any it may not take yet.
fn placement_problem(record: &Instance, e: &Entry, placement: Placement) -> Option<String> {
    let name = e.name;
    let p = placement.as_str();
    if !e.placements.contains(&placement) {
        let offered: Vec<&str> = e.placements.iter().map(|p| p.as_str()).collect();
        return Some(format!(
            "The capability \"{name}\" cannot run {p}: it offers {}.",
            offered.join(" or ")
        ));
    }
    if is_home(record) {
        return (placement != e.home).then(|| {
            let runs = match e.home_worker {
                Some(w) => format!("in its own Worker, {w}"),
                None => "inline".to_string(),
            };
            format!(
                "The capability \"{name}\" runs {runs} on the home instance; its placement there \
                 is read-only, and moving it is a code landing, not a record change."
            )
        });
    }
    (!linked_placements(e).contains(&placement)).then(|| {
        format!(
            "The capability \"{name}\" cannot run {p} on a linked instance yet: only inline is \
             accepted."
        )
    })
}

/// What is wrong with the catalogue capabilities `record` lists, for record validation: a name
/// the catalogue does not know, one every instance has, a home-only one on a record that is not
/// home, one a linked instance may not enable yet, one without the capabilities it requires, or
/// a placement it may not have ([`placement_problem`]).
pub fn problems(record: &Instance) -> Vec<String> {
    let home = is_home(record);
    let mut out = Vec::new();
    for name in record.capabilities.keys() {
        let Some(e) = find(name) else {
            out.push(format!(
                "The capability \"{name}\" is not one pigeon knows."
            ));
            continue;
        };
        if e.always && e.availability == Availability::HomeOnly {
            out.push(format!(
                "The capability \"{name}\" is always on on the home instance and home-only; \
                 leave it out of capabilities."
            ));
            continue;
        }
        if e.always {
            out.push(format!(
                "The capability \"{name}\" is on every instance; leave it out of capabilities."
            ));
            continue;
        }
        if e.availability == Availability::HomeOnly && !home {
            out.push(format!(
                "The capability \"{name}\" is home-only: only the home instance may enable it."
            ));
            continue;
        }
        if !home && !e.linked {
            out.push(format!(
                "The capability \"{name}\" cannot be enabled on a linked instance yet."
            ));
        }
        if let Some(p) = record.capabilities[name].placement
            && let Some(why) = placement_problem(record, e, p)
        {
            out.push(why);
        }
        match (name.as_str(), record.capabilities[name].team_id.as_deref()) {
            (crate::digitalocean::NAME, Some(id))
                if pigeon_cloud::compute::is_digitalocean_team_id(id) => {}
            (crate::digitalocean::NAME, _) => {
                out.push("DigitalOcean requires a valid team_id.".into());
            }
            (_, Some(_)) => {
                out.push(format!(
                    "The capability \"{name}\" does not accept a team_id."
                ));
            }
            _ => {}
        }
        if let Some(spaces) = &record.capabilities[name].spaces {
            if name != crate::digitalocean::NAME {
                out.push(format!(
                    "The capability \"{name}\" does not accept a Spaces binding."
                ));
            } else if let Err(why) = spaces.validate() {
                out.push(why.into());
            }
        }
        if name != crate::digitalocean::NAME && record.capabilities[name].droplet_health {
            out.push(format!(
                "The capability \"{name}\" does not accept Droplet health checks."
            ));
        }
        if name != crate::data_store::NAME
            && (record.capabilities[name].multipart_publisher.is_some()
                || record.capabilities[name].multipart_mint)
        {
            out.push(format!(
                "The capability \"{name}\" does not accept a Data multipart publisher."
            ));
        }
        out.extend(crate::ingest::connections::field_problems(record, name));
        if let Some(problem) =
            crate::ingest::scaleway_source::field_problems(name, &record.capabilities[name])
        {
            out.push(problem);
        }
        if let Some(source) = &record.capabilities[name].backblaze {
            if name != crate::ingest::NAME {
                out.push(format!(
                    "The capability \"{name}\" does not accept a Backblaze source."
                ));
            } else if let Err(why) = source.validate() {
                out.push(why.into());
            } else if crate::data_store::settings(record)
                .and_then(|data| data.backup.as_ref())
                .is_some_and(|backup| backup.bucket.eq_ignore_ascii_case(&source.bucket))
            {
                out.push("Backblaze ingest and backup must use separate buckets.".into());
            }
        }
        if name == crate::ingest::NAME
            && let Some(why) = crate::instances::data_ingest_runtime::record_problem(record)
        {
            out.push(why.into());
        }
        // MCP Federation's own grants are its declaration's rule (`federation::OPTIONS`).
        let grants = &record.capabilities[name].federation;
        if name != crate::federation::NAME && !grants.is_empty() {
            out.push(
                "MCP Federation requires distinct peers, people, apps and approved read tools."
                    .into(),
            );
        }
        out.extend(crate::data_store::field_problems(
            name,
            &record.capabilities[name],
        ));
        if name == crate::data_store::NAME {
            out.extend(crate::data_store::placement_problems(record));
        }
        out.extend(crate::email::field_problems(
            record,
            name,
            &record.capabilities[name],
        ));
        for r in e.requires {
            if !record.capabilities.contains_key(*r) {
                out.push(format!(
                    "The capability \"{name}\" needs \"{r}\" enabled beside it."
                ));
            }
        }
    }
    out
}

/// The capabilities enabled on `record`, by name: those its profile fields enable (`scope`),
/// then the hosted ones [`hosted_enabled`] says are, in the order `hosted` lists them.
pub fn enabled(
    record: &Instance,
    scope: &crate::instances::tools::Scope,
    hosted: &crate::Hosted,
) -> Vec<&'static str> {
    let mut out = scope.capabilities().to_vec();
    for c in hosted.capabilities {
        let name = c.name();
        if hosted_enabled(record, name) && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Capability options (docs/plans/capability-options.md): how each capability is on, what it
// needs, and what Disable also removes, for `capability_options` and `capabilities_options`.
// ---------------------------------------------------------------------------------------------

/// A capability an instance enables by a profile field of its record
/// (`instances::tools::CAPABILITIES`), or one set by its field alone (redirects), with what the
/// console's Capabilities view says of it.
pub struct Profile {
    pub name: &'static str,
    /// Where it sits in the record, dotted.
    pub field: &'static str,
    pub on: On,
    /// The capabilities it needs on beside it.
    pub requires: &'static [&'static str],
    /// What it does, when the catalogue has no entry for it.
    pub about: &'static str,
    /// What Disable does, in one sentence; empty: the generic sentence.
    pub effect: &'static str,
    /// What the record lacks before it can be on, in words; `None` when nothing.
    pub needs: fn(&Instance) -> Option<&'static str>,
    /// The list row's summary and the drawer's header facts, from the record.
    pub facts: fn(&Instance) -> Vec<(String, String)>,
}

fn nothing(_: &Instance) -> Option<&'static str> {
    None
}

fn no_facts(_: &Instance) -> Vec<(String, String)> {
    Vec::new()
}

fn repo_text(record: &Instance) -> Option<String> {
    use crate::instances::record::RepoRef;
    let repo = serde_json::to_value(record.repo.as_ref()?).ok()?;
    match record.repo.as_ref()? {
        RepoRef::Artifacts { .. } => Some(format!(
            "{}/{}",
            repo["namespace"].as_str()?,
            repo["repo"].as_str()?
        )),
        _ => repo["full_name"].as_str().map(str::to_string),
    }
}

fn repository(record: &Instance) -> Vec<(String, String)> {
    repo_text(record)
        .map(|r| vec![("Repository".to_string(), r)])
        .unwrap_or_default()
}

fn published_site(record: &Instance) -> Vec<(String, String)> {
    match &record.publishing {
        Some(pigeon_core::site_publish::Profile::Enabled { site }) => {
            vec![("Site".to_string(), site.clone())]
        }
        _ => Vec::new(),
    }
}

fn served_by(record: &Instance) -> Vec<(String, String)> {
    record
        .worker
        .iter()
        .map(|w| ("Served by".to_string(), w.clone()))
        .collect()
}

/// The capabilities a record enables by its profile fields, in the console's order.
pub const PROFILES: &[Profile] = &[
    Profile {
        name: "publishing",
        field: "site.publishing",
        on: On::State,
        requires: &[],
        about: "Publish the instance's site from its repository",
        effect: "",
        needs: |r| r.sites.is_empty().then_some("a site in the record"),
        facts: published_site,
    },
    Profile {
        name: "site_passkeys",
        field: "site.passkeys",
        on: On::NonEmpty,
        requires: &["publishing"],
        about: "Gate a site's platform subdomains behind visitor passkeys",
        effect: "",
        needs: nothing,
        facts: no_facts,
    },
    Profile {
        name: "data-read",
        field: "data.read",
        on: On::State,
        requires: &[crate::data_store::NAME],
        about: "Read the objects of one approved bucket, beside the data store",
        effect: "",
        needs: nothing,
        facts: no_facts,
    },
    Profile {
        name: "source",
        field: "repo.source",
        on: On::State,
        requires: &[],
        about: "Mirror the instance's repository and read its files",
        effect: "Stops reading the repository's files.",
        needs: |r| r.repo.is_none().then_some("a repository in the record"),
        facts: repository,
    },
    Profile {
        name: "ci",
        field: "ci",
        on: On::State,
        requires: &[],
        about: "See CI jobs of the record's repository",
        effect: "",
        needs: |r| {
            (!(is_home(r)
                && matches!(
                    r.repo,
                    Some(crate::instances::record::RepoRef::Artifacts { .. })
                )))
            .then_some("a home-account Artifacts repository")
        },
        facts: repository,
    },
    Profile {
        name: "observability",
        field: "observability",
        on: On::State,
        requires: &[],
        about: "Read Worker metrics, errors and cost",
        effect: "",
        needs: |r| r.worker.is_none().then_some("a Worker in the record"),
        facts: served_by,
    },
    Profile {
        name: "redirects",
        field: "network.redirects",
        on: On::NonEmpty,
        requires: &[],
        about: "Redirect hosts to other addresses",
        effect: "Removes every redirect from the record. Their hosts stay attached to the \
                 instance's Worker: pigeon never detaches them.",
        needs: |r| {
            if r.zones.is_empty() {
                Some("a zone in the record")
            } else if r.worker.is_none() {
                Some("a Worker in the record")
            } else {
                None
            }
        },
        facts: served_by,
    },
];

/// The profile capability `name`, if it is one.
pub fn profile(name: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.name == name)
}

/// Where capability `name`'s settings sit in the record, dotted: its profile field, its
/// catalogue entry's `field`, else `capabilities.<name>`.
pub fn field_of(name: &str) -> String {
    match profile(name) {
        Some(p) => p.field.to_string(),
        None => crate::instances::layout::path_of(name).join("."),
    }
}

/// How capability `name` is on: as its declaration says, else as its profile does, else by
/// its catalogue entry.
pub fn on_of(name: &str) -> On {
    crate::console::options::declared(name)
        .map(|o| o.on)
        .or_else(|| profile(name).map(|p| p.on))
        .unwrap_or(On::Entry)
}

/// Whether capability `name` is on for `record` (`json`: the record as it serializes), when it
/// is on as `on` says. A profile capability also needs each it requires on (site passkeys need
/// publishing); a catalogue entry is on as [`hosted_enabled`] says.
pub fn is_on(record: &Instance, json: &serde_json::Value, name: &str, on: On) -> bool {
    let field = crate::console::options::at(json, &field_of(name));
    let own = match on {
        On::State => field["state"] == "enabled",
        On::NonEmpty => crate::console::options::is_set(field),
        On::Entry => match find(name) {
            Some(_) => hosted_enabled(record, name),
            None => crate::console::options::is_set(field),
        },
    };
    own && profile(name).is_none_or(|p| p.requires.iter().all(|r| is_on(record, json, r, on_of(r))))
}

/// What capability `name` needs before it can be on for `record`: each capability it requires
/// that is not on (`capability` set), and what the record lacks (`capability` null).
pub fn needs(
    record: &Instance,
    json: &serde_json::Value,
    name: &str,
) -> Vec<crate::console::options::Need> {
    use crate::console::options::Need;
    let requires = profile(name)
        .map(|p| p.requires)
        .or_else(|| find(name).map(|e| e.requires))
        .unwrap_or(&[]);
    let mut out: Vec<Need> = requires
        .iter()
        .filter(|r| !is_on(record, json, r, on_of(r)))
        .map(|r| Need {
            capability: Some((*r).to_string()),
            why: format!("Needs {r} on beside it."),
        })
        .collect();
    if let Some(why) = profile(name).and_then(|p| (p.needs)(record)) {
        out.push(Need {
            capability: None,
            why: format!("Needs {why}."),
        });
    }
    // Jobs on a linked instance keeps its audit records in a bucket of the instance's own
    // account (`record::validate`), so it needs the account linked.
    if name == JOBS
        && !is_home(record)
        && !matches!(
            &record.account,
            AccountRef::Linked {
                account_id: Some(_)
            }
        )
    {
        out.push(Need {
            capability: None,
            why: "Needs a linked Cloudflare account, for its audit bucket.".into(),
        });
    }
    out
}

/// The capabilities Disable of `name` also removes: those that require it (by their catalogue
/// entry or profile), transitively, in catalogue then profile order.
pub fn dependents(name: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    let mut todo = vec![name.to_string()];
    while let Some(n) = todo.pop() {
        let direct = CATALOGUE
            .iter()
            .filter(|e| e.requires.contains(&n.as_str()))
            .map(|e| e.name)
            .chain(
                PROFILES
                    .iter()
                    .filter(|p| p.requires.contains(&n.as_str()))
                    .map(|p| p.name),
            );
        for d in direct {
            if d != name && !out.contains(&d) {
                out.push(d);
                todo.push(d.to_string());
            }
        }
    }
    out
}
