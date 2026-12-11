//! The shared Sites account owns the admission and reservation index. An instance still owns its
//! independently approved OAuth link and can only act on resources it reserves in that account.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use super::{
    plan::{Ledger, Observed, Step},
    record::{AccountRef, Instance, Target},
};
use crate::users::directory;

pub(crate) mod conversion;
pub mod evidence;
mod moving;
pub mod retiring;
pub(crate) mod secret_write;
pub(crate) mod zone;
pub use zone::TenantZone;

pub const ADMIT: &str = "shared-sites-admit";
pub const STATUS: &str = "shared_sites_status";
pub const MEMBERSHIP_SCOPE: &str = "shared Sites admission";

pub(crate) fn key(account: &str) -> String {
    format!("cf-account-tenancy:{account}")
}

pub fn linked_id(record: &Instance) -> Option<&str> {
    match &record.account {
        AccountRef::Linked { account_id } => account_id.as_deref(),
        AccountRef::Home => None,
    }
}

pub fn profile_problem(record: &Instance) -> Option<&'static str> {
    profile_problem_in(record, None)
}

/// Checks an apex tenant mail edit against the authoritative account inventory.
pub fn profile_problem_in(record: &Instance, group: Option<&Group>) -> Option<&'static str> {
    if !record.shared_sites {
        return None;
    }
    if linked_id(record).is_none() {
        return Some("Shared Sites needs an exact linked Cloudflare account ID.");
    }
    if record.ci.is_some()
        || record.observability.is_some()
        || record.source.is_some()
        || record.platform.is_some()
        || record
            .capabilities
            .keys()
            .any(|name| !TENANT_CAPABILITIES.contains(&name.as_str()))
    {
        return Some(
            "A shared account tenant permits Sites, a Data store in its own Worker, MCP \
             Federation, Jobs and DigitalOcean, Scaleway or Backblaze ingest only.",
        );
    }
    if crate::email::settings(record).is_some()
        && (!crate::email::enabled(record) || !crate::email::field_problems(record).is_empty())
    {
        return Some(
            "Shared tenant mail needs valid Data email configuration on its own subdomain or owned zone.",
        );
    }
    if let Some(domain) = crate::email::tenant_apex(record)
        && !group.is_some_and(|group| {
            linked_id(record) == Some(group.account_id.as_str())
                && group.members.contains(&record.id)
                && group.tenant_zone(&record.id, &domain).is_some()
        })
    {
        return Some("Shared tenant mail on a zone apex needs an owned zone.");
    }
    if let Some(reason) = data_problem(record) {
        return Some(reason);
    }
    if let Some(reason) = ingest_problem(record) {
        return Some(reason);
    }
    match (record.worker.is_some(), record.sites.is_empty()) {
        (true, true) => return Some("A Shared Sites tenant must name its Worker and sites."),
        (false, false) => return Some("A Shared Sites tenant must name its Worker and sites."),
        (false, true) if !record.redirects.is_empty() => {
            return Some("Redirects are served by the tenant's own Worker: name one and a site.");
        }
        _ => {}
    }
    if record
        .sites
        .iter()
        .flat_map(|site| &site.targets)
        .any(|target| matches!(target, Target::Zone { .. } | Target::Subdomain { .. }))
    {
        return Some(
            "Shared Sites supports custom domains, path mounts, and private-account Worker previews.",
        );
    }
    None
}

/// The catalogue capabilities a shared account tenant may enable
/// (docs/plans/shared-data-tenants.md, docs/plans/shared-tenant-ingest.md).
pub const TENANT_CAPABILITIES: [&str; 7] = [
    crate::email::NAME,
    crate::data_store::NAME,
    crate::federation::NAME,
    crate::catalogue::JOBS,
    crate::cloud_scope::NAME,
    crate::digitalocean::NAME,
    crate::ingest::NAME,
];

/// The owner of the one claim no single instance owns: the account's Secrets Store. Never an
/// instance id (ids are lowercase labels).
pub const SHARED: &str = "*account";
/// The id of the account's Secrets Store claim. An account holds one store.
pub const STORE: &str = "secrets-store";

/// What a shared account tenant's Data store may be (docs/plans/shared-data-tenants.md,
/// docs/plans/shared-tenant-ingest.md, docs/plans/shared-tenant-backblaze.md,
/// docs/plans/shared-tenant-backup.md): the store in its own Worker, `{instance}-data`, with its
/// bucket and D1, a minted multipart publisher, for Backblaze connections one ingest Container
/// whose runner is pinned by digest in this account's registry, and a B2 backup audited in its
/// own Jobs bucket. No whole-zone mail or hand-made publisher credential.
fn data_problem(record: &Instance) -> Option<&'static str> {
    let settings = crate::data_store::settings(record)?;
    if crate::data_store::placement(record) != crate::catalogue::Placement::OwnWorker {
        return Some("A shared account tenant runs its Data store in its own Worker.");
    }
    if settings.multipart_publisher.is_some()
        || settings.read.is_some()
        || settings.domain.is_some()
        || !settings.addresses.is_empty()
        || !settings.connections.is_empty()
        || !settings.source_generations.is_empty()
        || settings.audit_bucket.is_some()
    {
        return Some(
            "A shared account tenant's Data store has no hand-made multipart publisher, \
             external read, or mail fields outside data.email.",
        );
    }
    // The backup's terminal receipts go to the tenant's own Jobs audit bucket, never another's
    // (docs/plans/shared-tenant-backup.md).
    if settings.backup.is_some()
        && crate::data_store::backup_audit_bucket(record)
            != Some(crate::jobs_audit::record_default_bucket(record).as_str())
    {
        return Some(
            "A shared account tenant's Data backup needs Jobs with its own audit bucket, \
             named for the instance.",
        );
    }
    // So does the export's report, with or without a backup (docs/plans/data-export.md).
    if settings.export.is_some()
        && crate::data_store::export_audit_bucket(record)
            != Some(crate::jobs_audit::record_default_bucket(record).as_str())
    {
        return Some(
            "A shared account tenant's Data export needs Jobs with its own audit bucket, \
             named for the instance.",
        );
    }
    // The runner image: one, pinned to a digest in this account's registry at a full revision
    // (`data_ingest_runtime::record_problem`), never another registry's or a tag.
    if super::data_ingest_runtime::record_problem(record).is_some() {
        return Some(
            "A shared account tenant's ingest Container runs one runner image, pinned to a \
             digest in this account's registry and a full Git revision.",
        );
    }
    None
}

/// Jobs, the Cloud Gateway, DigitalOcean and Data ingest for a shared account tenant
/// (docs/plans/shared-tenant-ingest.md, docs/plans/shared-tenant-scaleway.md,
/// docs/plans/shared-tenant-backblaze.md): each inline, Jobs with its own default audit bucket,
/// and ingest only through named DigitalOcean Spaces, Scaleway Object Storage or Backblaze B2
/// connections into its own Data store: never the single-source `scaleway` or `backblaze`
/// fields. Each Backblaze connection pins its runner (`runtime`): a tenant runs it only in its
/// own Data Worker's Container.
fn ingest_problem(record: &Instance) -> Option<&'static str> {
    use crate::catalogue::Placement;
    let apart = [
        crate::catalogue::JOBS,
        crate::cloud_scope::NAME,
        crate::digitalocean::NAME,
        crate::ingest::NAME,
    ];
    if apart.iter().any(|name| {
        record
            .capabilities
            .get(*name)
            .is_some_and(|s| s.placement.is_some_and(|p| p != Placement::Inline))
    }) {
        return Some(
            "A shared account tenant runs Jobs, Cloud, DigitalOcean and Data ingest inline.",
        );
    }
    if record.capabilities.contains_key(crate::catalogue::JOBS)
        && crate::jobs_audit::configured_bucket(record)
            != Some(crate::jobs_audit::record_default_bucket(record).as_str())
    {
        return Some(
            "A shared account tenant's Jobs needs its own audit bucket, named for the instance.",
        );
    }
    let ingest = record.capabilities.get(crate::ingest::NAME)?;
    if !crate::data_store::enabled(record)
        || ingest.backblaze.is_some()
        || ingest.scaleway.is_some()
        || ingest.connections.values().any(|binding| match binding {
            crate::ingest::connections::Binding::DigitalOcean(_)
            | crate::ingest::connections::Binding::Scaleway(_) => false,
            crate::ingest::connections::Binding::Backblaze(source) => source.runtime.is_none(),
        })
        || ingest
            .source_generations
            .keys()
            .any(|name| !ingest.connections.contains_key(name))
        || crate::ingest::connections::owned_bindings(record).is_err()
    {
        return Some(
            "A shared account tenant ingests only from DigitalOcean Spaces, Scaleway Object \
             Storage or Backblaze B2 connections (each Backblaze one with its runner pinned) \
             into its own Data store.",
        );
    }
    None
}

/// Whether two claimed names overlap: equal, or, for Secrets Store slots, one namespace
/// holding the other's name.
pub fn overlaps(a: &Resource, b: &Resource) -> bool {
    if a.kind == Kind::Domain && b.kind == Kind::Domain {
        return a.id.eq_ignore_ascii_case(&b.id);
    }
    let secret = |kind| matches!(kind, Kind::Secret | Kind::SecretPrefix);
    if !secret(a.kind) || !secret(b.kind) {
        return a == b;
    }
    match (a.kind == Kind::SecretPrefix, b.kind == Kind::SecretPrefix) {
        (true, true) => a.id.starts_with(&b.id) || b.id.starts_with(&a.id),
        (true, false) => b.id.starts_with(&a.id),
        (false, true) => a.id.starts_with(&b.id),
        (false, false) => a.id == b.id,
    }
}

/// Whether claim `resource` covers Secrets Store slot `slot`.
pub fn covers(resource: &Resource, slot: &str) -> bool {
    match resource.kind {
        Kind::Secret => resource.id == slot,
        Kind::SecretPrefix => slot.len() > resource.id.len() && slot.starts_with(&resource.id),
        _ => false,
    }
}

/// The namespace of `instance`'s DigitalOcean compute slots for `team`
/// (`DO_COMPUTE_<scope>_`, the scope keyed to the instance and the team), if the team is valid.
pub fn compute_prefix(instance: &str, team: &str) -> Option<String> {
    let probe = pigeon_cloud::digitalocean_compute::Pin {
        team: team.into(),
        generation: "0".repeat(24),
    };
    let slot = probe.binding(instance)?;
    Some(slot[..slot.len() - 24].to_string())
}

/// The namespace of `instance`'s Scaleway compute slots for `project`
/// (`SCW_COMPUTE_<scope>_`, the scope keyed to the instance and the project), if the project is
/// valid (docs/plans/shared-tenant-scaleway.md).
pub fn scaleway_compute_prefix(instance: &str, project: &str) -> Option<String> {
    let probe = pigeon_ingest::scaleway::ComputePin {
        project: project.into(),
        generation: "0".repeat(24),
    };
    let slot = probe.binding(instance)?;
    Some(slot[..slot.len() - 24].to_string())
}

/// The Scaleway projects of `record`'s named Scaleway connections, each once.
fn scaleway_projects(record: &Instance) -> BTreeSet<&str> {
    record
        .capabilities
        .get(crate::ingest::NAME)
        .into_iter()
        .flat_map(|settings| settings.connections.values())
        .filter_map(|binding| match binding {
            crate::ingest::connections::Binding::Scaleway(source) => Some(source.project.as_str()),
            _ => None,
        })
        .collect()
}

/// The Secrets Store names a tenant's record needs: its minted publisher's slot namespace, its
/// DigitalOcean compute slot namespace, a Scaleway compute slot namespace for each Scaleway
/// project it connects, each staged source slot (Spaces or Scaleway), and, with any of them, the
/// account's one store (owned by the account, [`SHARED`]). Each slot name is derived from the
/// instance id, or from the store's own name (its publisher and B2 key slots), so no two
/// admitted instances' names can be the same: overlapping names are refused ([`overlaps`]).
pub fn secret_resources(record: &Instance) -> Vec<Resource> {
    if record.shared_sites {
        linked_secret_resources(record)
    } else {
        Vec::new()
    }
}

/// Whether `record` keeps keys in its linked account's Secrets Store.
pub fn needs_secrets(record: &Instance) -> bool {
    !linked_secret_resources(record).is_empty()
}

fn linked_secret_resources(record: &Instance) -> Vec<Resource> {
    let mut out = Vec::new();
    if !crate::data_store::enabled(record) {
        return out;
    }
    if super::data_mint::mints(record) {
        out.push(Resource::new(
            Kind::SecretPrefix,
            &super::data_publisher::slot_prefix(record),
        ));
    }
    if let Some(prefix) =
        crate::digitalocean::team(record).and_then(|team| compute_prefix(&record.id, team))
    {
        out.push(Resource::new(Kind::SecretPrefix, &prefix));
    }
    for project in scaleway_projects(record) {
        if let Some(prefix) = scaleway_compute_prefix(&record.id, project) {
            out.push(Resource::new(Kind::SecretPrefix, &prefix));
        }
    }
    for source in crate::ingest::connections::owned_bindings(record).unwrap_or_default() {
        out.push(Resource::new(Kind::Secret, &source.slot));
    }
    // A tenant's B2 backup key, in its own `DATA_B2_{STORE}` slot, `{STORE}_B2_KEY` when its
    // store carries a name of its own (docs/plans/shared-tenant-backup.md). The incumbent's
    // backup key stays as before.
    if let Some(slot) = tenant_backup_slot(record) {
        out.push(Resource::new(Kind::Secret, &slot));
    }
    // A tenant's Data export key, in its own `DATA_B2X_{STORE}` slot (docs/plans/data-export.md),
    // and so the incumbent's, which reserves it at its re-review.
    if let Some(slot) = tenant_export_slot(record).or_else(|| incumbent_export_slot(record)) {
        out.push(Resource::new(Kind::Secret, &slot));
    }
    if !out.is_empty() {
        out.push(Resource::new(Kind::SecretsStore, STORE));
    }
    out
}

/// The Secrets Store slot of a tenant's B2 backup key, when its record has a backup
/// (docs/plans/shared-tenant-backup.md): `DATA_B2_{STORE}` of its own `{instance}-data`, or
/// `{STORE}_B2_KEY` of a store with its own name (`data_store::b2_slot`).
pub fn tenant_backup_slot(record: &Instance) -> Option<String> {
    (record.shared_sites && crate::data_store::backup(record).is_some())
        .then(|| crate::data_store::b2_slot(record))
}

/// The Secrets Store slot of a tenant's Data export key, when its record names an export, with
/// or without a backup (docs/plans/data-export.md): `DATA_B2X_{STORE}`, or
/// `{STORE}_B2_EXPORT_KEY` of a store with its own name (`data_store::export_slot`).
pub fn tenant_export_slot(record: &Instance) -> Option<String> {
    (record.shared_sites && crate::data_store::export(record).is_some())
        .then(|| crate::data_store::export_slot(record))
}

/// The same slot for a shared account's incumbent (a record without `shared_sites`) whose record
/// names an export: the incumbent reserves it at its re-review, as a tenant does at admission,
/// so no tenant can take it (docs/plans/data-export.md).
pub fn incumbent_export_slot(record: &Instance) -> Option<String> {
    (!record.shared_sites && crate::data_store::export(record).is_some())
        .then(|| crate::data_store::export_slot(record))
}

/// The backup queue and its dead-letter queue of a tenant's own store (`{instance}-data`, or
/// the store's own name, `data_store::store_name`), when its
/// record has a backup (docs/plans/shared-tenant-backup.md) or an export, which runs on the
/// same queue (docs/plans/data-export.md). Queue names are unique in an account, so they are
/// claimed like a Worker; an existing queue is never adopted.
pub fn tenant_backup_queues(record: &Instance) -> Vec<String> {
    if !record.shared_sites
        || (crate::data_store::backup(record).is_none()
            && crate::data_store::export(record).is_none())
    {
        return Vec::new();
    }
    let data = crate::data_store::store_name(record);
    vec![
        pigeon_ingest::datastore::backup_queue(&data),
        pigeon_ingest::datastore::backup_dlq(&data),
    ]
}

/// The Container application a tenant runs its Backblaze ingest in: the one attached to its own
/// Data Worker (`data_ingest_runtime::application_name` of `data_store::store_name`: its
/// `{instance}-data`, or the store's own name), when its record
/// pins a runner (docs/plans/shared-tenant-backblaze.md). Application names are unique in an
/// account, so it is claimed like a Worker.
pub fn container_app(record: &Instance) -> Option<String> {
    record.shared_sites.then(|| ingest_app(record)).flatten()
}

pub(crate) fn ingest_app(record: &Instance) -> Option<String> {
    (crate::data_store::enabled(record)
        && !crate::data_store::inline(record)
        && super::data_ingest_runtime::configured(record).is_some())
    .then(|| super::data_ingest_runtime::application_name(&crate::data_store::store_name(record)))
}

/// Whether a tenant's record needs the account's Secrets Store.
pub fn needs_store(record: &Instance) -> bool {
    !secret_resources(record).is_empty()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Worker,
    Bucket,
    Domain,
    Database,
    Queue,
    /// The account's one Secrets Store, owned by the account ([`SHARED`]): created once, by the
    /// first reviewed apply that needs it, and never deleted by a tenant.
    SecretsStore,
    /// One Secrets Store slot, by its exact name.
    Secret,
    /// Every Secrets Store slot whose name starts with this, derived from the instance's id or
    /// its store's own name.
    SecretPrefix,
    /// An account API token, by its Cloudflare id, recorded when a tenant's apply mints it.
    Token,
    /// A Cloudflare Container application, by its account-unique name: the ingest Container
    /// attached to a tenant's own Data Worker (docs/plans/shared-tenant-backblaze.md). Registry
    /// images are never claimed: a tenant only references a digest.
    ContainerApp,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub kind: Kind,
    pub id: String,
}

impl Resource {
    fn new(kind: Kind, id: &str) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub resource: Resource,
    pub owner: String,
    /// The provider's custom-domain attachment id, when the hostname has been attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Active {
    pub instance: String,
    pub token: String,
}

/// The evidence and versions verified when a dedicated account was converted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Adoption {
    pub linked_ms: i64,
    pub ledger_digest: String,
    pub evidence_digest: String,
    pub converted_ms: i64,
}

/// Evidence reviewed for the current record, independent of the original adoption.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IncumbentReview {
    pub linked_ms: i64,
    pub ledger_digest: String,
    pub evidence_digest: String,
    pub reviewed_ms: i64,
}

/// The previously dedicated instance whose applied footprint can be maintained in the account.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Incumbent {
    pub instance: String,
    pub record_version: u64,
    pub resources: Vec<Resource>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub publisher_mint: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<super::data_ingest_runtime::Ownership>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<Adoption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<IncumbentReview>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub zones: BTreeSet<String>,
    /// Retained zone names, so a tenant cannot reserve mail in them even on a no-op plan.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub zone_names: BTreeSet<String>,
    /// A moved resident's zones not yet active in this account
    /// (docs/plans/instance-account-move.md): their names stay reserved, and a re-review is due
    /// until each has arrived.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub arriving: BTreeSet<String>,
}

impl Incumbent {
    /// Whether the review covers `version` completely. A review stored before retained zone
    /// names were recorded (zone IDs without names) is due again, so a re-review can fill them.
    pub fn reviewed_at(&self, version: u64) -> bool {
        self.review.is_some()
            && self.record_version == version
            && (self.zones.is_empty() || !self.zone_names.is_empty())
            && self.arriving.is_empty()
    }
}

/// An instance moved out of this account to another (docs/plans/instance-account-move.md). Its
/// claims stay where they are, and its implied names and zone names stay reserved here, until a
/// separate cleanup approval removes what it left behind.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Departed {
    pub owner: Incumbent,
    /// The account it moved to.
    pub account: String,
    pub moved_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub account_id: String,
    pub revision: u64,
    pub members: BTreeSet<String>,
    pub claims: Vec<Claim>,
    pub active: Option<Active>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incumbent: Option<Incumbent>,
    /// Dedicated-style instances moved in from another account, each kept with an incumbent's
    /// footprint and maintenance rules beside the account's own incumbent
    /// (docs/plans/instance-account-move.md).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub residents: Vec<Incumbent>,
    /// Instances moved out of this account, whose names stay reserved until cleanup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub departed: Vec<Departed>,
    /// Admitted tenants with exclusive authority over a verified Cloudflare zone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenant_zones: Vec<TenantZone>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub account_id: String,
    pub instance: String,
    pub record_version: u64,
    pub revision: u64,
    pub resources: Vec<Resource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenant_zones: Vec<TenantZone>,
    /// The Data store's own name, when the record overrides it (`data.store` with
    /// `data.store_override`): [`permit_step`] then names the store, its slots and its queues
    /// after it. Absent, as in every proof made before it existed, the store is the derived
    /// `{instance}-data`; absent fields keep a stored proof's hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_store: Option<String>,
}

/// The reviewed inventory and the independent OAuth consent generation used to observe it.
#[derive(Clone, Debug, Serialize)]
pub struct Reviewed {
    pub proof: Proof,
    pub linked_ms: i64,
    #[serde(skip)]
    inventory: String,
}

impl Reviewed {
    pub fn new(group: &Group, proof: Proof, linked_ms: i64) -> Self {
        let mut inventory = group.clone();
        inventory.revision = 0;
        inventory.active = None;
        let inventory = pigeon_core::oauth::hash(&json!(inventory).to_string());
        Self {
            proof,
            linked_ms,
            inventory,
        }
    }
}

pub fn resources(record: &Instance) -> Vec<Resource> {
    let mut resources = BTreeSet::new();
    if let Some(worker) = &record.worker {
        resources.insert(Resource::new(Kind::Worker, worker));
    }
    for site in &record.sites {
        resources.insert(Resource::new(Kind::Bucket, &site.bucket));
        for target in &site.targets {
            if let Target::Domain { hostname } | Target::PathMount { hostname, .. } = target {
                resources.insert(Resource::new(Kind::Domain, hostname));
            }
        }
    }
    for redirect in &record.redirects {
        resources.insert(Resource::new(Kind::Domain, &redirect.host));
    }
    if record.shared_sites
        && let Some(host) = crate::email::domain(record)
    {
        resources.insert(Resource::new(Kind::Domain, &host));
    }
    if record.shared_sites && crate::data_store::enabled(record) {
        let data = crate::data_store::store_name(record);
        resources.insert(Resource::new(Kind::Worker, &data));
        resources.insert(Resource::new(Kind::Bucket, &data));
        resources.insert(Resource::new(Kind::Database, &data));
        resources.insert(Resource::new(
            Kind::Database,
            &pigeon_ingest::datastore::catalog_name(&data),
        ));
    }
    for queue in tenant_backup_queues(record) {
        resources.insert(Resource::new(Kind::Queue, &queue));
    }
    if record.shared_sites
        && let Some(audit) = crate::jobs_audit::configured_bucket(record)
    {
        resources.insert(Resource::new(Kind::Bucket, audit));
    }
    if let Some(app) = container_app(record) {
        resources.insert(Resource::new(Kind::ContainerApp, &app));
    }
    resources.extend(secret_resources(record));
    resources.into_iter().collect()
}

/// Resources a reviewed incumbent can reserve in addition to its original claims.
pub fn incumbent_resources(record: &Instance) -> Vec<Resource> {
    let mut wanted: BTreeSet<_> = resources(record).into_iter().collect();
    if crate::data_store::enabled(record) {
        let data = crate::data_store::store_name(record);
        wanted.insert(Resource::new(Kind::Bucket, &data));
        wanted.insert(Resource::new(Kind::Database, &data));
        if !crate::data_store::inline(record) {
            wanted.insert(Resource::new(Kind::Worker, &data));
            wanted.insert(Resource::new(
                Kind::Database,
                &pigeon_ingest::datastore::catalog_name(&data),
            ));
        }
        // The backup queues, for a backup or an export: the export runs on the same queue
        // (docs/plans/data-export.md).
        if crate::data_store::backup(record).is_some()
            || crate::data_store::export(record).is_some()
        {
            wanted.extend([
                Resource::new(Kind::Queue, &pigeon_ingest::datastore::backup_queue(&data)),
                Resource::new(Kind::Queue, &pigeon_ingest::datastore::backup_dlq(&data)),
            ]);
        }
    }
    if let Some(audit) = crate::jobs_audit::configured_bucket(record) {
        wanted.insert(Resource::new(Kind::Bucket, audit));
    }
    if let Some(app) = ingest_app(record) {
        wanted.insert(Resource::new(Kind::ContainerApp, &app));
    }
    wanted.extend(linked_secret_resources(record));
    wanted.into_iter().collect()
}

impl Group {
    pub fn new(account_id: String) -> Self {
        Self {
            account_id,
            revision: 0,
            members: BTreeSet::new(),
            claims: Vec::new(),
            active: None,
            incumbent: None,
            residents: Vec::new(),
            departed: Vec::new(),
            tenant_zones: Vec::new(),
        }
    }

    /// The incumbent-style footprint of `instance`: the account's incumbent, or a resident moved
    /// in from another account.
    pub fn entry(&self, instance: &str) -> Option<&Incumbent> {
        self.incumbent
            .iter()
            .chain(&self.residents)
            .find(|owner| owner.instance == instance)
    }

    pub(crate) fn entry_mut(&mut self, instance: &str) -> Option<&mut Incumbent> {
        self.incumbent
            .iter_mut()
            .chain(self.residents.iter_mut())
            .find(|owner| owner.instance == instance)
    }

    /// Every footprint whose zones and implied names stay reserved from tenants: the incumbent,
    /// the residents, and the instances that moved away.
    pub fn reserved(&self) -> impl Iterator<Item = &Incumbent> {
        self.incumbent
            .iter()
            .chain(&self.residents)
            .chain(self.departed.iter().map(|gone| &gone.owner))
    }

    /// Whether `zone_id` is one of an incumbent-style footprint's reviewed zones.
    fn reserved_zone(&self, zone_id: &str) -> bool {
        self.reserved().any(|owner| owner.zones.contains(zone_id))
    }

    /// Capture the destination's existing ledger without adopting any new resources.
    pub fn with_incumbent(
        record: &Instance,
        ledger: &Ledger,
        runtime: Option<super::data_ingest_runtime::Ownership>,
    ) -> std::result::Result<Self, String> {
        let account = linked_id(record).ok_or("The destination needs an exact linked account.")?;
        if record.shared_sites {
            return Err("An incoming Sites tenant cannot become the destination incumbent.".into());
        }

        let mut footprint: BTreeSet<_> = ledger
            .workers
            .iter()
            .map(|(name, _)| Resource::new(Kind::Worker, name))
            .chain(
                ledger
                    .buckets
                    .iter()
                    .map(|name| Resource::new(Kind::Bucket, name)),
            )
            .chain(
                ledger
                    .domains
                    .iter()
                    .map(|name| Resource::new(Kind::Domain, name)),
            )
            .chain(
                ledger
                    .databases
                    .iter()
                    .map(|name| Resource::new(Kind::Database, name)),
            )
            .chain(
                ledger
                    .queues
                    .iter()
                    .map(|name| Resource::new(Kind::Queue, name)),
            )
            .collect();
        if resources(record)
            .iter()
            .any(|resource| !footprint.contains(resource))
        {
            return Err(
                "The destination has a site resource without matching applied ownership.".into(),
            );
        }

        if let Some(reason) = super::data_ingest_runtime::record_problem(record) {
            return Err(reason.into());
        }
        let worker = crate::data_store::store_name(record);
        match (
            super::data_ingest_runtime::configured(record),
            runtime.as_ref(),
        ) {
            (None, None) => (),
            (Some(configured), Some(owner))
                if owner.matches(account, &worker, configured)
                    && footprint.contains(&Resource::new(Kind::Worker, &worker)) => {}
            _ => return Err(
                "The destination's configured Container runtime lacks matching applied ownership."
                    .into(),
            ),
        }
        if crate::data_store::enabled(record) {
            let data = crate::data_store::store_name(record);
            if !footprint.contains(&Resource::new(Kind::Bucket, &data))
                || !footprint.contains(&Resource::new(Kind::Database, &data))
                || (!crate::data_store::inline(record)
                    && !footprint.contains(&Resource::new(Kind::Worker, &data)))
            {
                return Err("The destination Data footprint is not fully applied.".into());
            }
        }
        if crate::data_store::backup(record).is_some() {
            let data = crate::data_store::store_name(record);
            if [
                pigeon_ingest::datastore::backup_queue(&data),
                pigeon_ingest::datastore::backup_dlq(&data),
            ]
            .iter()
            .any(|name| !footprint.contains(&Resource::new(Kind::Queue, name)))
            {
                return Err(
                    "The destination's existing backup queues are not fully applied.".into(),
                );
            }
        }
        let publisher_mint = super::data_mint::mints(record);
        if publisher_mint {
            let bucket = crate::data_store::store_name(record);
            let rotation_ready = ledger.multipart.as_ref().is_some_and(|minted| {
                minted.bucket == bucket
                    && pigeon_ingest::managed_destination::digest(&minted.fingerprint)
                    && minted.slot == super::data_publisher::slot(record, &minted.fingerprint)
                    && pigeon_core::workers::valid_segment(&minted.token)
            });
            if !rotation_ready {
                return Err("The existing multipart publisher must be applied before staging the shared account.".into());
            }
        }
        if let Some(audit) = crate::jobs_audit::configured_bucket(record) {
            // A Jobs audit bucket may be created directly by the account owner. This claim
            // prevents a staged site from claiming its name, but does not allow it to be written
            // by any incumbent maintenance step.
            footprint.insert(Resource::new(Kind::Bucket, audit));
        }
        let resources: Vec<_> = footprint.into_iter().collect();
        let mut group = Self::new(account.into());
        group.claims = resources
            .iter()
            .cloned()
            .map(|resource| Claim {
                resource,
                owner: record.id.clone(),
                provider_id: None,
            })
            .collect();
        group.incumbent = Some(Incumbent {
            instance: record.id.clone(),
            record_version: record.version,
            resources,
            publisher_mint,
            runtime,
            adoption: None,
            review: None,
            zones: BTreeSet::new(),
            zone_names: record
                .zones
                .iter()
                .chain(&ledger.email_zones)
                .cloned()
                .collect(),
            arriving: BTreeSet::new(),
        });
        Ok(group)
    }

    /// Whether `instance` keeps an incumbent's footprint here: the incumbent, or a resident.
    pub fn is_incumbent(&self, instance: &str) -> bool {
        self.entry(instance).is_some()
    }

    /// Check a normal incumbent edit while preserving the account and conversion identity.
    pub fn incumbent_edit(
        &self,
        prior: &Instance,
        next: &Instance,
    ) -> std::result::Result<(), String> {
        if prior.id != next.id || prior.account != next.account || next.shared_sites {
            return Err(
                "An incumbent cannot change its Cloudflare account or Shared Sites status.".into(),
            );
        }
        if self.active.is_some() {
            return Err("A shared Sites apply is already active in this account.".into());
        }
        self.incumbent_jobs_edit(prior, next)?;
        self.check_incumbent_record(next)
    }

    pub(crate) fn check_incumbent_record(
        &self,
        record: &Instance,
    ) -> std::result::Result<(), String> {
        if record.shared_sites
            || linked_id(record) != Some(self.account_id.as_str())
            || !self.is_incumbent(&record.id)
        {
            return Err("The incumbent account or ownership changed.".into());
        }
        if let Some(reason) = super::data_ingest_runtime::record_problem(record) {
            return Err(reason.into());
        }
        for resource in incumbent_resources(record) {
            if let Some(claim) = self.conflict(&record.id, &resource) {
                return Err(format!(
                    "{} is reserved by instance {}.",
                    resource.id, claim.owner
                ));
            }
        }
        Ok(())
    }

    pub fn is_adopted(&self, instance: &str) -> bool {
        self.entry(instance)
            .is_some_and(|owner| owner.adoption.is_some())
    }

    pub fn accepts_incumbent_sibling(&self, record: &Instance) -> bool {
        self.is_adopted(&record.id) && self.prepare(record, &[]).is_ok()
    }

    /// Reserve only the reviewed destination Worker and bucket for a dormant source.
    pub fn reserve_stage(
        &mut self,
        destination_owner: &str,
        logical_source: &str,
        resources: &[Resource],
        reviewed_revision: u64,
        token: &str,
    ) -> std::result::Result<(), String> {
        if !self.is_incumbent(destination_owner)
            || logical_source.is_empty()
            || logical_source == destination_owner
            || self.members.contains(logical_source)
            || self.active.is_some()
            || reviewed_revision != self.revision
            || token.is_empty()
        {
            return Err("The destination group changed or cannot stage this source.".into());
        }
        if resources.len() != 2
            || !resources
                .iter()
                .any(|resource| resource.kind == Kind::Worker)
            || !resources
                .iter()
                .any(|resource| resource.kind == Kind::Bucket)
            || resources
                .iter()
                .any(|resource| !pigeon_core::workers::valid_segment(&resource.id))
        {
            return Err("Staging requires exactly one reviewed Worker and bucket.".into());
        }

        if resources.iter().any(|resource| {
            self.owner(resource)
                .is_some_and(|claim| claim.owner != logical_source)
        }) || self
            .claims
            .iter()
            .any(|claim| claim.owner == logical_source && !resources.contains(&claim.resource))
        {
            return Err("The destination resources conflict with reserved ownership.".into());
        }
        self.advance()?;
        for resource in resources {
            if self.owner(resource).is_none() {
                self.claims.push(Claim {
                    resource: resource.clone(),
                    owner: logical_source.into(),
                    provider_id: None,
                });
            }
        }
        self.active = Some(Active {
            instance: logical_source.into(),
            token: token.into(),
        });
        Ok(())
    }

    fn advance(&mut self) -> std::result::Result<(), String> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("The account inventory revision is exhausted.")?;
        Ok(())
    }

    pub fn admit(
        &mut self,
        instance: &str,
        reviewed_revision: u64,
    ) -> std::result::Result<(), String> {
        if self.active.is_some() || self.revision != reviewed_revision {
            return Err("The account inventory changed or has an active apply.".into());
        }
        if !self.members.contains(instance) {
            self.advance()?;
            self.members.insert(instance.into());
        }
        Ok(())
    }

    pub fn owner(&self, resource: &Resource) -> Option<&Claim> {
        self.claims.iter().find(|claim| &claim.resource == resource)
    }

    /// The namespaces the incumbent's existing footprint implies without listing them: its
    /// minted publisher's slots (`DATA_R2_PUBLISH_{hash16}_`, from its id alone) and its applied
    /// ingest Container application. A tenant's names never overlap them.
    fn implied(&self) -> Vec<Claim> {
        let mut out = Vec::new();
        for incumbent in self.reserved() {
            let claim = |kind, id: &str| Claim {
                resource: Resource::new(kind, id),
                owner: incumbent.instance.clone(),
                provider_id: None,
            };
            if incumbent.publisher_mint {
                out.push(claim(
                    Kind::SecretPrefix,
                    &super::data_publisher::slot_prefix_for(&incumbent.instance, None),
                ));
            }
            if let Some(runtime) = &incumbent.runtime {
                out.push(claim(Kind::ContainerApp, &runtime.application));
            }
        }
        out
    }

    /// A claim, held by another instance (the incumbent's implied ones included), that
    /// overlaps `resource`. The account's Secrets Store is shared, never a conflict.
    pub fn conflict(&self, instance: &str, resource: &Resource) -> Option<Claim> {
        self.claims
            .iter()
            .cloned()
            .chain(self.implied())
            .find(|claim| {
                claim.owner != instance
                    && !(claim.owner == SHARED && claim.resource.kind == Kind::SecretsStore)
                    && overlaps(&claim.resource, resource)
            })
            .or_else(|| {
                (resource.kind == Kind::Domain)
                    .then(|| self.tenant_domain_conflict(instance, &resource.id))
                    .flatten()
            })
    }

    /// Whether `record` may write, bind or remove Secrets Store slot `slot` in this account: a
    /// slot its approved record derives for it, admitted to this account, that no other
    /// instance's claim covers. The incumbent keeps any slot no other instance claims.
    pub fn permits_secret(&self, record: &Instance, slot: &str) -> bool {
        let wanted = Resource::new(Kind::Secret, slot);
        if linked_id(record) != Some(self.account_id.as_str())
            || self.conflict(&record.id, &wanted).is_some()
        {
            return false;
        }
        if let Some(owner) = self.entry(&record.id) {
            return !record.shared_sites
                && owner.record_version == record.version
                && (owner.review.is_none()
                    || linked_secret_resources(record)
                        .iter()
                        .any(|resource| covers(resource, slot)));
        }
        record.shared_sites
            && self.members.contains(&record.id)
            && profile_problem_in(record, Some(self)).is_none()
            && resources(record)
                .iter()
                .any(|resource| covers(resource, slot))
    }

    pub fn incumbent_needs_store(&self, record: &Instance) -> bool {
        self.entry(&record.id)
            .is_some_and(|owner| owner.review.is_some())
            && !linked_secret_resources(record).is_empty()
    }

    /// The recorded id of the account's Secrets Store, once a tenant's apply created it.
    pub fn store_id(&self) -> Option<&str> {
        self.owner(&Resource::new(Kind::SecretsStore, STORE))
            .and_then(|claim| claim.provider_id.as_deref())
    }

    fn active_for(&self, instance: &str, token: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.instance == instance && active.token == token)
    }

    pub(crate) fn owns_active_tenant_zone(
        &self,
        instance: &str,
        token: &str,
        zone: &str,
        zone_id: &str,
    ) -> bool {
        self.active_for(instance, token) && self.tenant_zone(instance, zone) == Some(zone_id)
    }

    /// Records the id of the Secrets Store the active apply of `instance` just created.
    pub fn record_store(&mut self, instance: &str, token: &str, store: &str) -> bool {
        if !cloudflare_id(store) || !self.active_for(instance, token) {
            return false;
        }
        let Some(claim) = self.claims.iter_mut().find(|claim| {
            claim.resource == Resource::new(Kind::SecretsStore, STORE) && claim.owner == SHARED
        }) else {
            return false;
        };
        match &claim.provider_id {
            Some(id) => id == store,
            None => {
                claim.provider_id = Some(store.into());
                true
            }
        }
    }

    /// Records account API token `id`, just minted by the active apply of `instance`, as its.
    pub fn record_token(&mut self, instance: &str, token: &str, id: &str) -> bool {
        if !cloudflare_id(id) || !self.active_for(instance, token) {
            return false;
        }
        let resource = Resource::new(Kind::Token, id);
        match self.owner(&resource) {
            Some(claim) => claim.owner == instance,
            None => {
                self.claims.push(Claim {
                    resource,
                    owner: instance.into(),
                    provider_id: None,
                });
                true
            }
        }
    }

    /// A tenant's step against the account's state: the store is created once, a token is
    /// revoked only by the instance that minted it, and every store a step names is the
    /// recorded one. The rest is [`permit_step`].
    fn permit_tenant_step(
        &self,
        record: &Instance,
        proof: &Proof,
        step: &Step,
    ) -> std::result::Result<(), String> {
        let refused = |why: &str| Err(why.to_string());
        let store_ok = |store: &str| self.store_id().is_none_or(|id| id == store);
        match step {
            // Mail is allowed only for the approved record, not merely because a name is in
            // the proof (a Domain resource can also come from a Sites target).
            Step::WriteEmailConfig { .. } | Step::CreateEmailRule { .. } | Step::AddDestination { .. } => {
                let config = crate::email::config(record).ok_or("No tenant mail configuration.")?;
                if crate::email::tenant_apex(record).is_some() && self.tenant_zone(&record.id, &config.domain).is_none() {
                    return refused("The tenant does not own the approved apex mail zone.");
                }
                let owns = |kind, name| proof.resources.contains(&Resource::new(kind, name));
                let store = crate::data_store::store_name(record);
                let allowed = owns(Kind::Domain, &config.domain) && match step {
                    Step::WriteEmailConfig { database, digest } => database == &store && owns(Kind::Database, database) && digest == &config.digest(),
                    Step::CreateEmailRule { domain, address, worker, zone, zone_id } => {
                        domain == &config.domain && worker == &store && owns(Kind::Worker, worker)
                            && super::data_plan::mail_zone(domain, &record.zones) == Some(zone)
                            && domain != zone && cloudflare_id(zone_id)
                            && !self.reserved_zone(zone_id)
                            && self.tenant_zones.iter().all(|owned| owned.instance == record.id || owned.zone_id != *zone_id)
                            && config.addresses.iter().any(|a| address == &format!("{}@{domain}", a.local))
                    }
                    Step::AddDestination { email } => config.destinations().contains(email),
                    _ => false,
                };
                return if allowed { Ok(()) } else { refused("The mail step is outside the tenant's approved domain, addresses, Data Worker or zone.") };
            }
            Step::EnableEmailRouting { zone, zone_id, .. } | Step::SetCatchAll { zone, zone_id, .. } => {
                if crate::email::tenant_apex(record).as_deref() != Some(zone)
                    || self.tenant_zone(&record.id, zone) != Some(zone_id)
                {
                    return refused("The tenant does not own the approved apex mail zone.");
                }
                return permit_step(proof, step);
            }
            Step::AttachDomain { hostname, .. } if crate::email::domain(record).as_ref() == Some(hostname)
                && !record.sites.iter().flat_map(|s| &s.targets).any(|t| matches!(t, Target::Domain { hostname: h } | Target::PathMount {hostname: h, ..} if h == hostname))
                && !record.redirects.iter().any(|r| r.host == *hostname) => {
                return refused("A mail-only hostname is not a Sites attachment.");
            }
            Step::CreateSecretsStore { name } => {
                if self.store_id().is_some() {
                    return refused("The account's Secrets Store already exists.");
                }
                if name != crate::secrets::LINKED_STORE
                    || !proof
                        .resources
                        .contains(&Resource::new(Kind::SecretsStore, STORE))
                {
                    return refused("The plan includes a write outside the reviewed Sites claims.");
                }
                return Ok(());
            }
            Step::RevokePublisherToken { token, bucket } => {
                let owned = self
                    .owner(&Resource::new(Kind::Token, token))
                    .is_some_and(|claim| claim.owner == record.id);
                if !owned || *bucket != crate::data_store::store_name(record) {
                    return refused("Only the instance that minted a token may revoke it.");
                }
                return Ok(());
            }
            Step::MintPublisherToken { store, .. } | Step::RemovePublisherSlot { store, .. }
                if !store_ok(store) =>
            {
                return refused("The step names a different Secrets Store.");
            }
            Step::UploadDataWorker {
                publisher,
                digitalocean_compute,
                scaleway_compute,
                ..
            } if publisher.as_ref().is_some_and(|p| !store_ok(&p.store))
                || digitalocean_compute
                    .as_ref()
                    .is_some_and(|c| !store_ok(&c.store))
                || scaleway_compute
                    .as_ref()
                    .is_some_and(|c| !store_ok(&c.store)) =>
            {
                return refused("The Data Worker binds a different Secrets Store.");
            }
            // Its ingest Container: exactly the runner its approved record pins, in its own
            // application, which no other instance holds (docs/plans/shared-tenant-backblaze.md).
            Step::UploadDataWorker { ingest_runtime, .. }
                if ingest_runtime.as_ref() != super::data_ingest_runtime::configured(record)
                    || (ingest_runtime.is_some()
                        && container_app(record).is_none_or(|app| {
                            self.conflict(&record.id, &Resource::new(Kind::ContainerApp, &app))
                                .is_some()
                        })) =>
            {
                return refused("The Data Worker's ingest Container is not this tenant's own.");
            }
            // Its backup: exactly the B2 bucket and inventory generation its approved record
            // names (docs/plans/shared-tenant-backup.md).
            Step::UploadDataWorker { backup, .. }
                if backup.as_deref()
                    != crate::data_store::backup(record).map(|b| b.bucket.as_str()) =>
            {
                return refused("The Data Worker's backup is not this tenant's approved one.");
            }
            Step::QueueBackupInventory {
                generation, rescan, ..
            } if super::data_plan::backup_generation_at(record, rescan.unwrap_or(0))
                .as_deref()
                != Some(generation.as_str()) =>
            {
                return refused("The backup inventory is not this tenant's approved one.");
            }
            _ => {}
        }
        permit_step(proof, step)?;
        // Every slot a tenant's step names must be its own, never another's.
        for slot in step_slots(record, step) {
            if !self.permits_secret(record, &slot) {
                return refused("The plan names a Secrets Store slot another instance holds.");
            }
        }
        Ok(())
    }

    fn proof(&self, record: &Instance) -> std::result::Result<Proof, String> {
        if let Some(incumbent) = self.entry(&record.id) {
            if record.version != incumbent.record_version {
                return Err("This incumbent record needs re-review. Open Cloudflare link → Review incumbent changes.".into());
            }
            if record.shared_sites
                || linked_id(record) != Some(self.account_id.as_str())
                || self.active.is_some()
                || incumbent.resources.iter().any(|resource| {
                    self.owner(resource)
                        .is_none_or(|claim| claim.owner != record.id)
                })
            {
                return Err(
                    "The incumbent account, approved record, or ownership footprint changed."
                        .into(),
                );
            }
            let mut resources: BTreeSet<_> = incumbent.resources.iter().cloned().collect();
            if let Some(runtime) = &incumbent.runtime {
                resources.insert(Resource::new(Kind::ContainerApp, &runtime.application));
            }
            if incumbent.review.is_some() {
                resources.extend(incumbent_resources(record));
            }
            for resource in &resources {
                if let Some(other) = self.conflict(&record.id, resource) {
                    return Err(format!(
                        "{} is reserved by instance {}.",
                        resource.id, other.owner
                    ));
                }
            }
            return Ok(Proof {
                account_id: self.account_id.clone(),
                instance: record.id.clone(),
                record_version: record.version,
                revision: self.revision,
                resources: resources.into_iter().collect(),
                tenant_zones: Vec::new(),
                data_store: crate::data_store::store_override(record).map(str::to_owned),
            });
        }
        if !record.shared_sites
            || linked_id(record) != Some(self.account_id.as_str())
            || !self.members.contains(&record.id)
        {
            return Err("This instance has not been admitted to this shared Sites account.".into());
        }
        if let Some(reason) = profile_problem_in(record, Some(self)) {
            return Err(reason.into());
        }
        if self.active.is_some() {
            return Err("A shared Sites apply is already active in this account.".into());
        }
        let host = crate::email::domain(record);
        for incumbent in self.reserved().filter(|_| host.is_some()) {
            let host = host.as_deref().unwrap_or_default();
            if !incumbent.zones.is_empty() && incumbent.zone_names.is_empty() {
                return Err(
                    "The incumbent's retained zone names are not recorded yet. Re-review the \
                     incumbent (shared_sites_incumbent_review, or Cloudflare link → Review \
                     incumbent changes) so they are, then plan again."
                        .into(),
                );
            }
            if incumbent
                .zone_names
                .iter()
                .chain(&incumbent.arriving)
                .any(|zone| host == *zone || host.ends_with(&format!(".{zone}")))
            {
                return Err(format!(
                    "{host} belongs to a zone reserved to {}.",
                    incumbent.instance
                ));
            }
        }
        let resources = resources(record);
        for resource in &resources {
            if let Some(owner) = self.conflict(&record.id, resource) {
                return Err(format!(
                    "{} is reserved by instance {}.",
                    resource.id, owner.owner
                ));
            }
        }
        Ok(Proof {
            account_id: self.account_id.clone(),
            instance: record.id.clone(),
            record_version: record.version,
            revision: self.revision,
            resources,
            tenant_zones: self
                .tenant_zones
                .iter()
                .filter(|zone| zone.instance == record.id)
                .cloned()
                .collect(),
            data_store: crate::data_store::store_override(record).map(str::to_owned),
        })
    }

    pub fn prepare(&self, record: &Instance, steps: &[Step]) -> std::result::Result<Proof, String> {
        let proof = self.proof(record)?;
        for step in steps.iter().filter(|step| step.changes()) {
            if let Some(incumbent) = self.entry(&record.id) {
                if let Step::CreateJobsAuditBucket { name } = step {
                    self.permit_incumbent_jobs(record, &proof, name)?;
                    continue;
                }
                // Its own steps as before; a token a tenant minted is never the incumbent's.
                if let Step::RevokePublisherToken { token, .. } = step
                    && self
                        .owner(&Resource::new(Kind::Token, token))
                        .is_some_and(|claim| claim.owner != record.id)
                {
                    return Err("This token belongs to another instance.".into());
                }
                if incumbent.review.is_some()
                    && let Step::CreateSecretsStore { .. } = step
                {
                    self.permit_tenant_step(record, &proof, step)?;
                    continue;
                }
                permit_incumbent_step(record, incumbent, &proof, step, self.store_id())?;
                for slot in step_slots(record, step) {
                    if !self.permits_secret(record, &slot) {
                        return Err("The plan names a Secrets Store slot outside this incumbent's reviewed claims.".into());
                    }
                }
            } else {
                if let Step::AttachDomain { zone_id, .. } = step
                    && (self.reserved_zone(zone_id)
                        || self
                            .tenant_zones
                            .iter()
                            .any(|zone| zone.instance != record.id && zone.zone_id == *zone_id))
                {
                    return Err("This Cloudflare zone is reserved to another instance.".into());
                }
                self.permit_tenant_step(record, &proof, step)?;
            }
        }
        Ok(proof)
    }

    pub fn reserve(
        &mut self,
        record: &Instance,
        reviewed: &Proof,
        token: &str,
    ) -> std::result::Result<(), String> {
        if token.is_empty() || self.proof(record)? != *reviewed {
            return Err("The reviewed account inventory or instance version changed.".into());
        }
        self.advance()?;
        for resource in &reviewed.resources {
            if self.owner(resource).is_none() {
                let owner = if resource.kind == Kind::SecretsStore {
                    SHARED.into()
                } else {
                    record.id.clone()
                };
                self.claims.push(Claim {
                    resource: resource.clone(),
                    owner,
                    provider_id: None,
                });
            }
        }
        self.active = Some(Active {
            instance: record.id.clone(),
            token: token.into(),
        });
        Ok(())
    }

    pub fn record_domain(
        &mut self,
        instance: &str,
        token: &str,
        hostname: &str,
        provider_id: &str,
    ) -> bool {
        let resource = Resource::new(Kind::Domain, hostname);
        if !pigeon_core::workers::valid_segment(provider_id)
            || !self
                .active
                .as_ref()
                .is_some_and(|active| active.instance == instance && active.token == token)
            || self.claims.iter().any(|claim| {
                claim.resource != resource && claim.provider_id.as_deref() == Some(provider_id)
            })
        {
            return false;
        }
        let Some(claim) = self
            .claims
            .iter_mut()
            .find(|claim| claim.resource == resource && claim.owner == instance)
        else {
            return false;
        };
        if claim
            .provider_id
            .as_ref()
            .is_some_and(|id| id != provider_id)
        {
            return false;
        }
        claim.provider_id = Some(provider_id.into());
        true
    }

    /// Release what the active apply of incumbent `instance` gave up
    /// (docs/plans/tenant-zone-ownership.md): its claim on custom domain `hostname`, or zone
    /// `zone` (`zone_id`) from its reviewed zones. Answers whether the apply is that
    /// instance's and the incumbent held them.
    pub fn release(
        &mut self,
        instance: &str,
        token: &str,
        hostname: Option<&str>,
        zone: Option<(&str, &str)>,
    ) -> bool {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.instance == instance && active.token == token)
        {
            return false;
        }
        let Some(owner) = self.entry_mut(instance) else {
            return false;
        };
        if let Some((name, zone_id)) = zone {
            owner.zones.remove(zone_id);
            owner.zone_names.remove(name);
        }
        if let Some(hostname) = hostname {
            let resource = Resource::new(Kind::Domain, hostname);
            owner.resources.retain(|held| held != &resource);
            self.claims
                .retain(|claim| !(claim.resource == resource && claim.owner == instance));
        }
        true
    }

    pub fn verify_observed(
        &self,
        record: &Instance,
        ledger: &Ledger,
        seen: &Observed,
        domains: &[(String, Option<String>)],
    ) -> std::result::Result<(), String> {
        let incumbent = self.entry(&record.id);
        let reviewed = incumbent.filter(|owner| owner.review.is_some());
        if let Some(owner) = reviewed {
            for domain in &seen.domains {
                if domain
                    .zone_id
                    .as_ref()
                    .is_none_or(|zone| !owner.zones.contains(zone))
                {
                    return Err(format!(
                        "{} is outside the incumbent's reviewed Cloudflare zones.",
                        domain.hostname
                    ));
                }
            }
        }
        let owns = |kind, id: &str| {
            self.owner(&Resource::new(kind, id))
                .is_some_and(|claim| claim.owner == record.id)
        };
        if seen.worker_exists
            && record.worker.as_ref().is_some_and(|worker| {
                !owns(Kind::Worker, worker)
                    || !ledger.workers.iter().any(|(name, _)| name == worker)
            })
        {
            return Err("An existing Worker has no reviewed shared-account ownership.".into());
        }
        let primary = record.sites.iter().find(|site| site.path_mount().is_none());
        let existing_buckets = seen.mount_buckets.iter().map(String::as_str).chain(
            primary
                .filter(|_| seen.bucket_exists)
                .map(|site| site.bucket.as_str()),
        );
        for name in existing_buckets {
            if !owns(Kind::Bucket, name) || !ledger.buckets.iter().any(|bucket| bucket == name) {
                return Err(format!(
                    "The existing R2 bucket {name} has no reviewed shared-account ownership."
                ));
            }
        }
        for resource in resources(record)
            .into_iter()
            .filter(|resource| resource.kind == Kind::Domain)
        {
            if let Some(recorded) = self
                .owner(&resource)
                .and_then(|claim| claim.provider_id.as_deref())
                && !domains
                    .iter()
                    .any(|(host, id)| host == &resource.id && id.as_deref() == Some(recorded))
            {
                return Err(format!(
                    "The owned custom domain {} changed or disappeared. Reconcile it before applying.",
                    resource.id
                ));
            }
        }
        for (hostname, provider_id) in domains {
            let resource = Resource::new(Kind::Domain, hostname);
            let claim = self.owner(&resource);
            if claim.is_some_and(|claim| {
                claim.owner == record.id
                    && provider_id.is_some()
                    && claim.provider_id == *provider_id
            }) && ledger.domains.contains(hostname)
            {
                continue;
            }
            let on_owned_worker = record.worker.as_ref().is_some_and(|worker| {
                owns(Kind::Worker, worker)
                    && ledger.workers.iter().any(|(name, _)| name == worker)
                    && seen.domains.iter().any(|domain| {
                        domain.hostname == *hostname && domain.service.as_ref() == Some(worker)
                    })
            });
            let legacy = incumbent.is_some_and(|owner| {
                owner.adoption.is_none()
                    && owner.review.is_none()
                    && owner.resources.contains(&resource)
            }) && claim
                .is_some_and(|claim| claim.owner == record.id && claim.provider_id.is_none())
                && ledger.domains.contains(hostname);
            let can_record = reviewed.is_some()
                && provider_id
                    .as_deref()
                    .is_some_and(pigeon_core::workers::valid_segment)
                && !ledger.domains.contains(hostname)
                && claim.is_none_or(|claim| {
                    claim.owner == record.id
                        && (claim.provider_id.is_none() || claim.provider_id == *provider_id)
                })
                && self.conflict(&record.id, &resource).is_none();
            if !on_owned_worker || (!legacy && !can_record) {
                return Err(format!(
                    "The existing custom domain {hostname} has no matching owned provider ID."
                ));
            }
        }
        Ok(())
    }

    /// Existing applications require a claim and the Worker's own Durable Object namespace.
    /// A converted application also keeps the namespace observed at conversion.
    pub fn verify_container_apps(
        &self,
        record: &Instance,
        ledger: &Ledger,
        apps: &[(String, Option<String>)],
        namespace: Option<&str>,
    ) -> std::result::Result<(), String> {
        let adopted = self
            .entry(&record.id)
            .and_then(|owner| owner.runtime.as_ref());
        let Some(app) = ingest_app(record) else {
            return Ok(());
        };
        let data = crate::data_store::store_name(record);
        let owns = |kind: Kind, id: &str| {
            self.owner(&Resource::new(kind, id))
                .is_some_and(|claim| claim.owner == record.id)
        };
        let matches = |name: &str, served: Option<&str>| {
            let resource = Resource::new(Kind::ContainerApp, name);
            (owns(Kind::ContainerApp, name) || adopted.is_some())
                && self.conflict(&record.id, &resource).is_none()
                && owns(Kind::Worker, &data)
                && ledger.workers.iter().any(|(worker, _)| *worker == data)
                && namespace.is_some()
                && served == namespace
                && adopted.is_none_or(|owner| {
                    owner.worker == data
                        && owner.application == name
                        && Some(owner.namespace.as_str()) == namespace
                })
        };
        let mut found = apps.iter().filter(|(name, _)| name == &app);
        match found.next() {
            Some((name, served)) if matches(name, served.as_deref()) && found.next().is_none() => {
                Ok(())
            }
            None if adopted.is_none() => Ok(()),
            _ => Err(format!(
                "The existing Container application {app} has no reviewed shared-account ownership."
            )),
        }
    }

    pub(crate) async fn observe_container_apps(
        &self,
        record: &Instance,
        ledger: &Ledger,
        bearer: &str,
    ) -> Result<()> {
        use super::data_ingest_runtime as runtime;
        if let Some(reason) = runtime::record_problem(record) {
            return Err(bad(reason));
        }
        if ingest_app(record).is_none() {
            return Ok(());
        }
        let data = crate::data_store::store_name(record);
        let apps = runtime::named(bearer, &self.account_id, &data).await?;
        let namespace = if apps.is_empty() {
            None
        } else {
            runtime::worker_namespace(bearer, &self.account_id, &data).await?
        };
        self.verify_container_apps(record, ledger, &apps, namespace.as_deref())
            .map_err(bad)?;
        if self.is_incumbent(&record.id)
            && let Some(namespace) = namespace
            && runtime::application(bearer, &self.account_id, &data, &namespace)
                .await?
                .is_none()
        {
            return Err(bad(
                "The Container application changed during ownership verification.",
            ));
        }
        Ok(())
    }

    // Recheck under the live Directory reservation before writing a shared account's Worker.
    pub(crate) async fn verify_incumbent_runtime_apply(
        &self,
        record: &Instance,
        ledger: &Ledger,
        token: &str,
        reservation: &str,
        worker: &str,
    ) -> Result<()> {
        let Some(owner) = self.entry(&record.id) else {
            return Err(bad(
                "The incumbent disappeared from the shared account inventory.",
            ));
        };
        let app = Resource::new(
            Kind::ContainerApp,
            &super::data_ingest_runtime::application_name(worker),
        );
        let claimed = self
            .owner(&app)
            .is_some_and(|claim| claim.owner == record.id)
            || owner
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.application == app.id);
        if !self.active_for(&record.id, reservation)
            || owner.record_version != record.version
            || !claimed
            || self.conflict(&record.id, &app).is_some()
        {
            return Err(bad(
                "The incumbent Container is outside the current reviewed reservation.",
            ));
        }
        self.observe_container_apps(record, ledger, token).await
    }

    pub fn finish(&mut self, token: &str) -> bool {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.token == token)
        {
            return false;
        }
        self.active = None;
        true
    }
}

/// The Secrets Store slots a tenant's step names or binds, each checked against the inventory.
fn step_slots(record: &Instance, step: &Step) -> Vec<String> {
    match step {
        Step::RemovePublisherSlot { slot, .. } => vec![slot.clone()],
        Step::UploadDataWorker {
            publisher,
            digitalocean_compute,
            scaleway_compute,
            backup,
            export,
            ..
        } => {
            let mut slots: Vec<String> = publisher.iter().map(|p| p.slot.clone()).collect();
            // A tenant's backup binds its B2 key slot (docs/plans/shared-tenant-backup.md).
            if record.shared_sites && backup.is_some() {
                slots.push(crate::data_store::b2_slot(record));
            }
            // And its export, its export key's slot (docs/plans/data-export.md).
            if record.shared_sites && export.is_some() {
                slots.push(crate::data_store::export_slot(record));
            }
            if let Some(compute) = scaleway_compute {
                slots.extend(
                    compute
                        .pins
                        .iter()
                        .filter_map(|entry| entry.pin.binding(&record.id)),
                );
            }
            if let Some(compute) = digitalocean_compute {
                slots.extend(
                    compute
                        .pins
                        .iter()
                        .filter_map(|entry| entry.pin.binding(&record.id)),
                );
            }
            slots.extend(
                crate::ingest::connections::owned_bindings(record)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|source| source.slot),
            );
            slots
        }
        _ => Vec::new(),
    }
}

/// What a shared account tenant's reviewed plan may do: each write bound to a name its proof
/// reserves. Steps on account-wide state (the Secrets Store, minted tokens) are decided against
/// the inventory too, by `Group::prepare`.
pub fn permit_step(proof: &Proof, step: &Step) -> std::result::Result<(), String> {
    let has = |kind, id: &str| proof.resources.contains(&Resource::new(kind, id));
    // The store's own name when the reviewed record overrides it, else `{instance}-data`.
    let data_overridden = proof.data_store.is_some();
    let data = proof
        .data_store
        .clone()
        .unwrap_or_else(|| pigeon_ingest::datastore::store_name(&proof.instance, false));
    let catalog = pigeon_ingest::datastore::catalog_name(&data);
    // Its publisher slots: `{STORE}_PUBLISH_…` of its own store's name, else
    // `DATA_R2_PUBLISH_{hash16}_…`, as the reviewed record reserved them.
    let publisher_prefix =
        super::data_publisher::slot_prefix_for(&proof.instance, proof.data_store.as_deref());
    let publisher_slot = |slot: &str| {
        has(Kind::SecretPrefix, &publisher_prefix)
            && super::data_publisher::is_slot(slot, &publisher_prefix)
    };
    // Its backup's queues and key slot, all named for its own Data store
    // (docs/plans/shared-tenant-backup.md).
    let backup_queue = pigeon_ingest::datastore::backup_queue(&data);
    let backup_dlq = pigeon_ingest::datastore::backup_dlq(&data);
    let backup_owned = has(Kind::Worker, &data)
        && has(Kind::Bucket, &data)
        && has(Kind::Queue, &backup_queue)
        && has(Kind::Queue, &backup_dlq);
    let owns_zone = |zone: &str, zone_id: &str| {
        proof.tenant_zones.iter().any(|claim| {
            claim.instance == proof.instance && claim.zone == zone && claim.zone_id == zone_id
        })
    };
    let allowed = match step {
        Step::EnableEmailRouting { zone, zone_id, .. } => {
            owns_zone(zone, zone_id) && has(Kind::Domain, zone)
        }
        Step::SetCatchAll {
            zone,
            zone_id,
            worker,
        } => {
            owns_zone(zone, zone_id)
                && has(Kind::Domain, zone)
                && worker == &data
                && has(Kind::Worker, worker)
        }
        Step::CreateQueue {
            name,
            consumer,
            dead_letter,
        } => {
            backup_owned
                && (*name == backup_queue || *name == backup_dlq)
                && consumer
                    .as_ref()
                    .is_none_or(|worker| *worker == data && *name == backup_queue)
                && dead_letter
                    .as_ref()
                    .is_none_or(|queue| *queue == backup_dlq && *name == backup_queue)
        }
        Step::ConfigureBackupConsumer {
            queue,
            worker,
            dead_letter,
        } => {
            backup_owned && *queue == backup_queue && *worker == data && *dead_letter == backup_dlq
        }
        Step::QueueBackupInventory { queue, .. } => backup_owned && *queue == backup_queue,
        Step::AddBucketNotification { bucket, queue } => {
            backup_owned && *bucket == data && *queue == backup_queue
        }
        Step::CreateBucket { name, .. } => has(Kind::Bucket, name),
        Step::UploadWorker {
            name,
            bucket,
            mounts,
            data,
            ..
        } => {
            has(Kind::Worker, name)
                && data.is_none()
                && bucket
                    .as_ref()
                    .is_none_or(|bucket| has(Kind::Bucket, bucket))
                && mounts
                    .iter()
                    .all(|m| has(Kind::Bucket, &m.bucket) && has(Kind::Domain, &m.hostname))
        }
        Step::EnableWorkersDev { name } => has(Kind::Worker, name),
        Step::AttachDomain {
            hostname, worker, ..
        } => has(Kind::Domain, hostname) && has(Kind::Worker, worker),
        Step::RegisterSiteMount { mount } => {
            has(Kind::Bucket, &mount.bucket) && has(Kind::Domain, &mount.hostname)
        }
        // A tenant's own Data store: its D1, its migrations and its own Worker, bound only to
        // its reserved bucket and database, with nothing account-wide.
        Step::CreateDatabase { name } | Step::Migrate { database: name, .. } => {
            has(Kind::Database, name)
        }
        Step::DropLegacyCatalog {
            database, tables, ..
        } => {
            database == &data
                && has(Kind::Database, database)
                && has(Kind::Database, &catalog)
                && tables.iter().all(|table| {
                    pigeon_ingest::datastore::LEGACY_CATALOG_TABLES.contains(&table.as_str())
                })
        }
        Step::UploadDataWorker {
            name,
            bucket,
            database,
            catalog: catalog_binding,
            backup,
            mail_import,
            mail_import_audit,
            ingest_runtime,
            publisher,
            scaleway_compute,
            digitalocean_compute,
            export,
            ..
        } => {
            has(Kind::Worker, name)
                && *bucket == data
                && has(Kind::Bucket, bucket)
                && database == &data
                && has(Kind::Database, database)
                && catalog_binding.as_ref().is_none_or(|bound| bound == &catalog && has(Kind::Database, bound))
                // A backup only from its own Data Worker, producing to its own queue, with its
                // key in its own slot.
                && backup.as_ref().is_none_or(|_| {
                    *name == data
                        && backup_owned
                        && has(Kind::Secret, &crate::data_store::b2_slot_for(&data, data_overridden))
                })
                // An export only from its own Data Worker, on its own backup queue (with or
                // without a backup), with its key in its own slot (docs/plans/data-export.md).
                && export.as_ref().is_none_or(|_| {
                    *name == data
                        && backup_owned
                        && has(
                            Kind::Secret,
                            &crate::data_store::export_slot_for(&data, data_overridden),
                        )
                })
                && !*mail_import
                && mail_import_audit.is_none()
                // An ingest Container only on its own Data Worker, in the application its proof
                // reserves, from a digest in this account's registry at a full revision.
                && ingest_runtime.as_ref().is_none_or(|runtime| {
                    *name == data
                        && runtime.valid_for(&proof.account_id)
                        && has(
                            Kind::ContainerApp,
                            &super::data_ingest_runtime::application_name(name),
                        )
                })
                // A publisher only for its own bucket, in its own slot namespace.
                && publisher.as_ref().is_none_or(|p| {
                    p.account == proof.account_id
                        && p.bucket == *bucket
                        && cloudflare_id(&p.store)
                        && publisher_slot(&p.slot)
                })
                // Compute slots only in its own namespaces, in this account.
                && digitalocean_compute.as_ref().is_none_or(|c| {
                    c.account == proof.account_id
                        && cloudflare_id(&c.store)
                        && c.pins.iter().all(|entry| {
                            entry.pin.binding(&proof.instance).is_some_and(|slot| {
                                proof.resources.iter().any(|r| covers(r, &slot))
                            })
                        })
                })
                && scaleway_compute.as_ref().is_none_or(|c| {
                    c.account == proof.account_id
                        && cloudflare_id(&c.store)
                        && c.pins.iter().all(|entry| {
                            entry.pin.binding(&proof.instance).is_some_and(|slot| {
                                proof.resources.iter().any(|r| covers(r, &slot))
                            })
                        })
                })
        }
        // The minted multipart publisher: only for its own Data bucket, its credential only in
        // its own slot namespace; the lifecycle rule only on that bucket.
        Step::SetMultipartLifecycle { bucket } => *bucket == data && has(Kind::Bucket, bucket),
        // Dehydrating (docs/plans/data-dehydrate.md): only its own Data bucket; the run step
        // checks the record's verified report again.
        Step::EmptyDataBucket { bucket, .. } | Step::DeleteDataBucket { bucket } => {
            *bucket == data && has(Kind::Bucket, bucket)
        }
        Step::MarkDehydrated { .. } => has(Kind::Bucket, &data),
        Step::MintPublisherToken { bucket, store } => {
            *bucket == data
                && has(Kind::Bucket, bucket)
                && has(Kind::SecretPrefix, &publisher_prefix)
                && cloudflare_id(store)
        }
        Step::RemovePublisherSlot { store, id, slot } => {
            cloudflare_id(store) && cloudflare_id(id) && publisher_slot(slot)
        }
        // Account-wide state: decided against the inventory (`Group::permit_tenant_step`).
        _ => false,
    };
    allowed
        .then_some(())
        .ok_or_else(|| "The plan includes a write outside the reviewed Sites claims.".into())
}

fn lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn cloudflare_id(value: &str) -> bool {
    lowercase_hex(value, 32)
}

fn permit_incumbent_step(
    record: &Instance,
    owner: &Incumbent,
    proof: &Proof,
    step: &Step,
    secrets_store: Option<&str>,
) -> std::result::Result<(), String> {
    let owns = |kind: Kind, id: &str| proof.resources.contains(&Resource::new(kind, id));
    let data_bucket = crate::data_store::store_name(record);
    let data = |name: &str| name == data_bucket && owns(Kind::Bucket, name);
    let data_catalog = pigeon_ingest::datastore::catalog_name(&data_bucket);
    let db = |name: &str| name == data_bucket && owns(Kind::Database, name);
    let catalog = |name: &str| name == data_catalog && owns(Kind::Database, name);
    let allowed = match step {
        Step::UploadWorker {
            name,
            bucket,
            mounts,
            data: inline,
            replaces,
            ..
        } => {
            (*replaces || owner.review.is_some())
                && owns(Kind::Worker, name)
                && bucket
                    .as_ref()
                    .is_none_or(|bucket| owns(Kind::Bucket, bucket))
                && mounts.iter().all(|mount| {
                    owns(Kind::Bucket, &mount.bucket) && owns(Kind::Domain, &mount.hostname)
                })
                && inline
                    .as_ref()
                    .is_none_or(|inline| data(&inline.bucket) && db(&inline.database))
        }
        Step::UploadDataWorker {
            name,
            replaces,
            bucket,
            database,
            catalog: catalog_binding,
            backup,
            mail_import,
            mail_import_audit,
            ingest_runtime,
            publisher,
            scaleway_compute,
            digitalocean_compute,
            export,
            ..
        } => {
            use super::data_ingest_runtime as runtime;
            // A Data export (docs/plans/data-export.md) only as the record approves it, from the
            // incumbent's own Data Worker, on its own backup queues, with its key in its own
            // reviewed slot and its report in its own Jobs audit bucket.
            let export_ok = export.as_deref().is_none_or(|bound| {
                crate::data_store::export_binding(record).as_ref() == Some(bound)
                    && name == &data_bucket
                    && owns(
                        Kind::Queue,
                        &pigeon_ingest::datastore::backup_queue(&data_bucket),
                    )
                    && owns(
                        Kind::Queue,
                        &pigeon_ingest::datastore::backup_dlq(&data_bucket),
                    )
                    && owns(Kind::Secret, &crate::data_store::export_slot(record))
                    && crate::data_store::export_audit_bucket(record)
                        .is_some_and(|audit| owns(Kind::Bucket, audit))
            });
            if !export_ok {
                return Err(
                    "The Data export is not the incumbent's approved one, on its own Data Worker, \
                     backup queues, key slot and Jobs audit bucket."
                        .into(),
                );
            }
            let app = runtime::application_name(name);
            let store_ok = |store: &str| {
                cloudflare_id(store) && secrets_store.is_none_or(|expected| expected == store)
            };
            let slots_covered = |slot: &str| proof.resources.iter().any(|r| covers(r, slot));
            (*replaces || owner.review.is_some())
                && name == &data_bucket
                && owns(Kind::Worker, name)
                && data(bucket)
                && db(database)
                && catalog_binding.as_deref().is_none_or(catalog)
                && backup.as_deref() == crate::data_store::backup(record).map(|b| b.bucket.as_str())
                && *mail_import == crate::data_store::mail_import_enabled(record)
                && mail_import_audit.as_deref()
                    == crate::data_store::mail_import_audit_bucket(record)
                && runtime::record_problem(record).is_none()
                && ingest_runtime.as_ref() == runtime::configured(record)
                && (ingest_runtime.is_none() || owner.adoption.is_some() || owner.review.is_some())
                && (owner.review.is_some()
                    || owner.runtime.as_ref().map(|applied| &applied.runtime)
                        == ingest_runtime.as_ref())
                && ingest_runtime.as_ref().is_none_or(|runtime| {
                    runtime.valid_for(&proof.account_id)
                        && (owns(Kind::ContainerApp, &app)
                            || owner.runtime.as_ref().is_some_and(|applied| {
                                applied.worker == *name && applied.application == app
                            }))
                })
                && publisher.as_ref().is_none_or(|publisher| {
                    publisher.account == proof.account_id
                        && publisher.bucket == *bucket
                        && store_ok(&publisher.store)
                        && super::data_publisher::is_slot(
                            &publisher.slot,
                            &super::data_publisher::slot_prefix(record),
                        )
                })
                && scaleway_compute.as_ref().is_none_or(|compute| {
                    compute.account == proof.account_id
                        && store_ok(&compute.store)
                        && compute.pins.iter().all(|entry| {
                            entry
                                .pin
                                .binding(&record.id)
                                .is_some_and(|slot| owner.review.is_none() || slots_covered(&slot))
                        })
                })
                && digitalocean_compute.as_ref().is_none_or(|compute| {
                    compute.account == proof.account_id
                        && store_ok(&compute.store)
                        && compute.pins.iter().all(|entry| {
                            entry
                                .pin
                                .binding(&record.id)
                                .is_some_and(|slot| owner.review.is_none() || slots_covered(&slot))
                        })
                })
        }
        Step::CreateBucket { name, .. } if owner.review.is_some() => {
            owns(Kind::Bucket, name)
                && crate::jobs_audit::configured_bucket(record).is_none_or(|audit| audit != name)
                && (data(name) || record.sites.iter().any(|site| site.bucket == *name))
        }
        Step::CreateDatabase { name } if owner.review.is_some() => db(name) || catalog(name),
        Step::CreateQueue {
            name,
            consumer,
            dead_letter,
        } if owner.review.is_some() => {
            owns(Kind::Queue, name)
                && consumer
                    .as_ref()
                    .is_none_or(|worker| owns(Kind::Worker, worker))
                && dead_letter
                    .as_ref()
                    .is_none_or(|queue| owns(Kind::Queue, queue))
        }
        Step::AttachDomain {
            hostname,
            worker,
            zone_id,
        } if owner.review.is_some() => {
            owns(Kind::Domain, hostname)
                && owns(Kind::Worker, worker)
                && owner.zones.contains(zone_id)
                && record.worker.as_deref() == Some(worker)
        }
        Step::AdoptDomain {
            hostname,
            worker,
            attachment,
        } if owner.review.is_some() => {
            owns(Kind::Domain, hostname)
                && owns(Kind::Worker, worker)
                && record.worker.as_deref() == Some(worker)
                && attachment.as_ref().is_some_and(|domain| {
                    domain.hostname == *hostname
                        && owner.zones.contains(&domain.zone_id)
                        && pigeon_core::workers::valid_segment(&domain.provider_id)
                })
        }
        // What it gives up, only of its own, and nothing its record still names (the planner
        // refuses those, `release::wanted`).
        Step::ReleaseDomain {
            hostname,
            attachment,
        } => {
            owns(Kind::Domain, hostname)
                && attachment.as_ref().is_none_or(|release| {
                    owns(Kind::Worker, &release.worker)
                        && cloudflare_id(&release.zone_id)
                        && pigeon_core::workers::valid_segment(&release.provider_id)
                })
        }
        Step::ReleaseMailZone { zone, zone_id } => {
            owner.zone_names.contains(zone) && cloudflare_id(zone_id)
        }
        Step::RegisterSiteMount { mount } if owner.review.is_some() => {
            owns(Kind::Bucket, &mount.bucket)
                && owns(Kind::Domain, &mount.hostname)
                && super::site_mount::configured(record).contains(mount)
        }
        Step::StartBrowseBackfill if owner.review.is_some() => {
            owns(Kind::Worker, &data_bucket)
                && data(&data_bucket)
                && db(&data_bucket)
                && catalog(&data_catalog)
                && super::data_ingest_runtime::configured(record).is_some()
        }
        Step::EnableWorkersDev { name } => owns(Kind::Worker, name),
        Step::Migrate { database, .. } => db(database) || catalog(database),
        Step::WriteEmailConfig { database, .. } => db(database),
        Step::DropLegacyCatalog {
            database, tables, ..
        } => {
            db(database)
                && catalog(&data_catalog)
                && tables.iter().all(|table| {
                    pigeon_ingest::datastore::LEGACY_CATALOG_TABLES.contains(&table.as_str())
                })
        }
        Step::SetMultipartLifecycle { bucket } => data(bucket),
        Step::EmptyDataBucket { bucket, .. } | Step::DeleteDataBucket { bucket } => data(bucket),
        Step::MarkDehydrated { .. } => data(&data_bucket),
        Step::ConfigureBackupConsumer {
            queue,
            worker,
            dead_letter,
        } => {
            owns(Kind::Worker, worker) && owns(Kind::Queue, queue) && owns(Kind::Queue, dead_letter)
        }
        Step::QueueBackupInventory { queue, .. } => owns(Kind::Queue, queue),
        Step::AddBucketNotification { bucket, queue } => data(bucket) && owns(Kind::Queue, queue),
        Step::MintPublisherToken { bucket, store } => {
            owner.publisher_mint && data(bucket) && cloudflare_id(store)
        }
        Step::RevokePublisherToken { token, bucket } => {
            // The caller's run step also checks the current instance's retired token ledger.
            owner.publisher_mint && data(bucket) && cloudflare_id(token)
        }
        Step::RemovePublisherSlot { store, id, slot } => {
            // The plan re-observes the exact provider ID for prior names in this namespace.
            owner.publisher_mint
                && cloudflare_id(store)
                && cloudflare_id(id)
                && super::data_publisher::is_slot(slot, &super::data_publisher::slot_prefix(record))
        }
        // Its mail, only in its own reviewed zones: Email Routing, the catch-all and literal
        // rules to its own mail Worker, stale records of an old provider, and the forward
        // destinations its record names (docs/plans/instance-account-move.md).
        Step::EnableEmailRouting { zone, zone_id, .. } if owner.review.is_some() => {
            owner.zones.contains(zone_id) && owner.zone_names.contains(zone)
        }
        Step::SetCatchAll {
            zone,
            zone_id,
            worker,
        }
        | Step::CreateEmailRule {
            zone,
            zone_id,
            worker,
            ..
        } if owner.review.is_some() => {
            owner.zones.contains(zone_id)
                && owner.zone_names.contains(zone)
                && owns(Kind::Worker, worker)
                && crate::data_store::worker(record).as_deref() == Some(worker.as_str())
        }
        Step::RemoveStaleDns { zone_id, .. } if owner.review.is_some() => {
            owner.zones.contains(zone_id)
        }
        Step::AddDestination { email } if owner.review.is_some() => {
            crate::email::config(record).is_some_and(|config| config.destinations().contains(email))
        }
        _ => false,
    };
    allowed.then_some(()).ok_or_else(|| {
        if owner.review.is_none() {
            "This operation needs an incumbent re-review. Open Cloudflare link → Review incumbent changes.".into()
        } else {
            "The incumbent plan needs an operation outside its reviewed ownership.".into()
        }
    })
}

pub async fn account_is_shared(env: &Env, account: &str) -> Result<bool> {
    Ok(group(env, account).await?.is_some())
}

pub async fn group(env: &Env, account: &str) -> Result<Option<Group>> {
    let raw = directory(env, "setting.get", json!({"key": key(account)})).await?;
    let group: Option<Group> = raw.as_str().map(serde_json::from_str).transpose()?;
    if group
        .as_ref()
        .is_some_and(|group| group.account_id != account)
    {
        return Err(bad(
            "The shared account inventory does not match its account.",
        ));
    }
    Ok(group)
}

pub fn bad(reason: impl Into<String>) -> Error {
    Error::RustError(reason.into())
}

pub fn digest(base: &str, proof: &Reviewed) -> String {
    pigeon_core::oauth::hash(&json!({"plan": base, "shared_sites": proof}).to_string())
}

/// Keep the whole reviewed ownership inventory bound to approval. Its reservation
/// counter is checked by the live Directory reservation, where it prevents races.
pub fn stable_digest(base: &str, reviewed: &Reviewed) -> String {
    let mut scope = reviewed.proof.clone();
    scope.revision = 0;
    pigeon_core::oauth::hash(
        &json!({
            "plan": base,
            "scope": scope,
            "inventory": reviewed.inventory,
            "linked_ms": reviewed.linked_ms,
        })
        .to_string(),
    )
}

/// A written publisher credential must only reach its bucket in the current account inventory.
pub async fn require_bucket(env: &Env, record: &Instance, bucket: &str) -> Result<()> {
    let Some(account) = linked_id(record) else {
        return Ok(());
    };
    let group = group(env, account).await?;
    if !record.shared_sites && group.is_none() {
        return Ok(());
    }
    let group = group.ok_or_else(|| bad("The shared account admission is missing."))?;
    let ledger = super::ledger(env, &record.id).await?;
    let approved = group.active.is_none()
        && group.proof(record).is_ok()
        && ledger.buckets.iter().any(|existing| existing == bucket)
        && group
            .owner(&Resource::new(Kind::Bucket, bucket))
            .is_some_and(|claim| claim.owner == record.id);
    approved
        .then_some(())
        .ok_or_else(|| bad("This site does not own the bucket in the shared account inventory."))
}

/// A Secrets Store slot write outside a plan (a DigitalOcean compute key, a staged Spaces source
/// key) must be `record`'s own in a shared account ([`Group::permits_secret`]).
pub async fn require_secret(env: &Env, record: &Instance, slot: &str) -> Result<()> {
    let Some(account) = linked_id(record) else {
        return Ok(());
    };
    match group(env, account).await? {
        None if !record.shared_sites => Ok(()),
        Some(group) if group.permits_secret(record, slot) => Ok(()),
        _ => Err(bad(
            "This Secrets Store slot is not this instance's in the shared account inventory.",
        )),
    }
}

impl Group {
    /// Only a dedicated Jobs destination can become a new incumbent claim.
    pub fn incumbent_jobs_edit(
        &self,
        prior: &Instance,
        next: &Instance,
    ) -> std::result::Result<(), String> {
        let Some(bucket) = crate::jobs_audit::configured_bucket(next) else {
            return Ok(());
        };
        if next.sites.iter().any(|site| site.bucket == bucket)
            || bucket == crate::data_store::store_name(next)
        {
            return Err(
                "Jobs needs a bucket separate from the instance's Sites and Data buckets.".into(),
            );
        }
        if crate::jobs_audit::configured_bucket(prior) == Some(bucket) {
            return Ok(());
        }
        let resource = Resource::new(Kind::Bucket, bucket);
        if !self.new_incumbent_jobs_bucket(next, bucket) || self.owner(&resource).is_some() {
            return Err("Choose the instance's default Jobs audit bucket, separate from any existing claim.".into());
        }
        Ok(())
    }

    fn new_incumbent_jobs_bucket(&self, record: &Instance, bucket: &str) -> bool {
        bucket == crate::jobs_audit::record_default_bucket(record)
            && crate::jobs_audit::configured_bucket(record) == Some(bucket)
            && bucket != crate::data_store::store_name(record)
            && !record.sites.iter().any(|site| site.bucket == bucket)
            && !self.legacy_incumbent_jobs_bucket(record, bucket)
    }

    pub fn legacy_incumbent_jobs_bucket(&self, record: &Instance, bucket: &str) -> bool {
        let resource = Resource::new(Kind::Bucket, bucket);
        self.entry(&record.id)
            .is_some_and(|owner| owner.resources.contains(&resource))
            && self
                .owner(&resource)
                .is_some_and(|claim| claim.owner == record.id)
    }

    pub fn incumbent_jobs_writable(
        &self,
        record: &Instance,
        ledger: &Ledger,
        bucket: &str,
    ) -> bool {
        self.entry(&record.id)
            .is_some_and(|owner| owner.record_version == record.version)
            && (self.legacy_incumbent_jobs_bucket(record, bucket)
                || (ledger.jobs_audit_buckets.iter().any(|name| name == bucket)
                    && self
                        .owner(&Resource::new(Kind::Bucket, bucket))
                        .is_some_and(|claim| claim.owner == record.id)))
    }

    fn permit_incumbent_jobs(
        &self,
        record: &Instance,
        proof: &Proof,
        name: &str,
    ) -> std::result::Result<(), String> {
        if self.new_incumbent_jobs_bucket(record, name)
            && proof.resources.contains(&Resource::new(Kind::Bucket, name))
        {
            Ok(())
        } else {
            Err("The Jobs audit bucket is outside the reviewed incumbent claims.".into())
        }
    }
}

impl Group {
    /// Whether a tenant may set up its Jobs audit bucket `bucket`: its record's own default name,
    /// not another instance's. `Ok(true)` when it already holds the claim, which alone lets an
    /// existing bucket be reused: an existing bucket is never adopted.
    pub fn jobs_audit_claim(
        &self,
        record: &Instance,
        bucket: &str,
    ) -> std::result::Result<bool, String> {
        let resource = Resource::new(Kind::Bucket, bucket);
        if !record.shared_sites
            || linked_id(record) != Some(self.account_id.as_str())
            || !self.members.contains(&record.id)
        {
            return Err("Jobs in a shared account is for an admitted tenant only.".into());
        }
        if bucket != crate::jobs_audit::record_default_bucket(record)
            || bucket == crate::data_store::store_name(record)
            || record.sites.iter().any(|site| site.bucket == bucket)
        {
            return Err("A tenant's Jobs audit bucket is its own, named for the instance.".into());
        }
        if let Some(other) = self.conflict(&record.id, &resource) {
            return Err(format!("{bucket} is reserved by instance {}.", other.owner));
        }
        Ok(self
            .owner(&resource)
            .is_some_and(|claim| claim.owner == record.id))
    }

    /// Reserves `record`'s Jobs audit bucket, before the setup creates it.
    pub fn claim_jobs_audit(
        &mut self,
        record: &Instance,
        bucket: &str,
    ) -> std::result::Result<(), String> {
        if self.active.is_some() {
            return Err("A shared account apply is active. Try again when it finishes.".into());
        }
        if self.jobs_audit_claim(record, bucket)? {
            return Ok(());
        }
        self.advance()?;
        self.claims.push(Claim {
            resource: Resource::new(Kind::Bucket, bucket),
            owner: record.id.clone(),
            provider_id: None,
        });
        Ok(())
    }
}

pub(crate) fn value(group: &Group) -> Result<String> {
    Ok(serde_json::to_string(group)?)
}

pub(crate) fn success(result: Value) -> Result<()> {
    if result == true {
        Ok(())
    } else {
        Err(bad(result
            .as_str()
            .unwrap_or("The reviewed shared account changed.")))
    }
}

/// Cloudflare's accepted administrator membership must name this exact account.
pub fn provider_admin(response: &Value, account: &str) -> bool {
    response.as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["account"]["id"].as_str() == Some(account)
                && row["status"] == "accepted"
                && row["roles"].as_array().is_some_and(|roles| {
                    roles.iter().any(|role| {
                        matches!(
                            role.as_str(),
                            Some("Administrator" | "Super Administrator - All Privileges")
                        )
                    })
                })
        })
    })
}

pub(crate) async fn status(env: &Env, instance: &str) -> Result<Value> {
    let record = super::one(env, instance)
        .await?
        .ok_or_else(|| bad("Unknown instance."))?;
    let account = linked_id(&record)
        .filter(|_| record.shared_sites)
        .ok_or_else(|| bad("This instance is not an explicit Shared Sites tenant."))?;
    let linked = crate::linked::link(env, instance)
        .await?
        .filter(|link| link.account_id == account);
    let group = group(env, account).await?;
    let admitted = group
        .as_ref()
        .is_some_and(|group| group.members.contains(instance));
    let target = linked.map(|link| {
        json!({
            "instance": instance, "account": account, "version": record.version,
            "revision": group.as_ref().map_or(0, |group| group.revision),
            "linked_ms": link.linked_ms,
        })
    });
    Ok(json!({"admitted":admitted,"target":target}))
}

pub(crate) async fn review(
    cx: &crate::Context<'_>,
    host: &str,
    write: &crate::console::write::Write<'_>,
) -> Result<Value> {
    crate::users::require_admin(cx.env, write.person, "shared Sites admission").await?;
    let target = &write.target;
    let instance = target["instance"]
        .as_str()
        .ok_or_else(|| bad("Select an instance."))?;
    let reviewed = status(cx.env, instance).await?;
    if reviewed["target"] != *target || reviewed["admitted"] == true {
        return Err(bad(
            "Refresh the admission review; the record, link, or account inventory changed.",
        ));
    }
    let account_id = target["account"]
        .as_str()
        .ok_or_else(|| bad("Select an account."))?;
    if account_id == cx.account.id {
        return Err(bad(
            "The platform account cannot be admitted as a shared linked account.",
        ));
    }
    let link = crate::linked::link(cx.env, instance)
        .await?
        .filter(|link| link.owned_by(&write.person.id))
        .ok_or_else(|| {
            bad("The Cloudflare administrator making the admission must own this OAuth link.")
        })?;
    if let Some(why) =
        crate::linked::capability_refusal(instance, MEMBERSHIP_SCOPE, link.scope.as_deref())
    {
        return Err(bad(why));
    }
    let account = crate::linked::account_for(cx.env, host, instance).await?;
    if account.id != account_id {
        return Err(bad("The linked account changed."));
    }
    conversion::verify_admin(&account).await?;
    Ok(json!({"instance":instance,"account":account_id,"scope":"Shared Sites"}))
}
