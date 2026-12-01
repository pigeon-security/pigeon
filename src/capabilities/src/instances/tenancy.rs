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
            .any(|name| name != crate::data_store::NAME && name != crate::federation::NAME)
    {
        return Some(
            "A shared account tenant permits Sites, a Data store in its own Worker and MCP \
             Federation only.",
        );
    }
    if let Some(reason) = data_problem(record) {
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

/// What a shared account tenant's Data store may be (docs/plans/shared-data-tenants.md): the
/// store in its own Worker, `{instance}-data`, with its bucket and D1, and nothing that needs
/// the account's Secrets Store, a zone, a Container or an account-wide token yet.
fn data_problem(record: &Instance) -> Option<&'static str> {
    let settings = crate::data_store::settings(record)?;
    if crate::data_store::placement(record) != crate::catalogue::Placement::OwnWorker {
        return Some("A shared account tenant runs its Data store in its own Worker.");
    }
    if settings.backup.is_some()
        || settings.multipart_publisher.is_some()
        || settings.multipart_mint
        || settings.read.is_some()
        || settings.domain.is_some()
        || !settings.addresses.is_empty()
        || !settings.connections.is_empty()
        || !settings.source_generations.is_empty()
        || settings.audit_bucket.is_some()
        || crate::jobs_audit::configured_bucket(record).is_some()
        || super::data_ingest_runtime::configured(record).is_some()
    {
        return Some(
            "A shared account tenant's Data store has no backup, multipart publisher, email, \
             ingest connections or Jobs yet.",
        );
    }
    None
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Worker,
    Bucket,
    Domain,
    Database,
    Queue,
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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub zones: BTreeSet<String>,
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
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub account_id: String,
    pub instance: String,
    pub record_version: u64,
    pub revision: u64,
    pub resources: Vec<Resource>,
}

/// The reviewed inventory and the independent OAuth consent generation used to observe it.
#[derive(Clone, Debug, Serialize)]
pub struct Reviewed {
    pub proof: Proof,
    pub linked_ms: i64,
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
    if record.shared_sites && crate::data_store::enabled(record) {
        let data = crate::data_store::store_name(record);
        resources.insert(Resource::new(Kind::Worker, &data));
        resources.insert(Resource::new(Kind::Bucket, &data));
        resources.insert(Resource::new(Kind::Database, &data));
    }
    resources.into_iter().collect()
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
        }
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
                    && minted.slot
                        == super::data_publisher::slot_for(&record.id, &minted.fingerprint)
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
            zones: BTreeSet::new(),
        });
        Ok(group)
    }

    pub fn is_incumbent(&self, instance: &str) -> bool {
        self.incumbent
            .as_ref()
            .is_some_and(|incumbent| incumbent.instance == instance)
    }

    pub fn is_adopted(&self, instance: &str) -> bool {
        self.incumbent
            .as_ref()
            .is_some_and(|owner| owner.instance == instance && owner.adoption.is_some())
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

    fn proof(&self, record: &Instance) -> std::result::Result<Proof, String> {
        if let Some(incumbent) = self
            .incumbent
            .as_ref()
            .filter(|incumbent| incumbent.instance == record.id)
        {
            if record.shared_sites
                || linked_id(record) != Some(self.account_id.as_str())
                || record.version != incumbent.record_version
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
            return Ok(Proof {
                account_id: self.account_id.clone(),
                instance: record.id.clone(),
                record_version: record.version,
                revision: self.revision,
                resources: incumbent.resources.clone(),
            });
        }
        if !record.shared_sites
            || linked_id(record) != Some(self.account_id.as_str())
            || !self.members.contains(&record.id)
        {
            return Err("This instance has not been admitted to this shared Sites account.".into());
        }
        if let Some(reason) = profile_problem(record) {
            return Err(reason.into());
        }
        if self.active.is_some() {
            return Err("A shared Sites apply is already active in this account.".into());
        }
        let resources = resources(record);
        for resource in &resources {
            if let Some(owner) = self
                .owner(resource)
                .filter(|claim| claim.owner != record.id)
            {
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
        })
    }

    pub fn prepare(&self, record: &Instance, steps: &[Step]) -> std::result::Result<Proof, String> {
        let proof = self.proof(record)?;
        for step in steps.iter().filter(|step| step.changes()) {
            if let Some(incumbent) = self
                .incumbent
                .as_ref()
                .filter(|owner| owner.instance == record.id)
            {
                permit_incumbent_step(record, incumbent, &proof, step)?;
            } else {
                if let Step::AttachDomain { zone_id, .. } = step
                    && self
                        .incumbent
                        .as_ref()
                        .is_some_and(|owner| owner.zones.contains(zone_id))
                {
                    return Err("This Cloudflare zone is reserved to the incumbent.".into());
                }
                permit_step(&proof, step)?;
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
                self.claims.push(Claim {
                    resource: resource.clone(),
                    owner: record.id.clone(),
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

    pub fn verify_observed(
        &self,
        record: &Instance,
        ledger: &Ledger,
        seen: &Observed,
        domains: &[(String, Option<String>)],
    ) -> std::result::Result<(), String> {
        if self.is_incumbent(&record.id) && !self.is_adopted(&record.id) {
            // Legacy custom-domain IDs were not recorded by this ledger. Existing applies
            // can observe these names, and the maintenance gate refuses any domain write.
            return Ok(());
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
            if !self
                .owner(&Resource::new(Kind::Domain, hostname))
                .is_some_and(|claim| {
                    claim.owner == record.id
                        && provider_id.is_some()
                        && claim.provider_id == *provider_id
                })
                || !ledger.domains.contains(hostname)
            {
                return Err(format!(
                    "The existing custom domain {hostname} has no matching owned provider ID."
                ));
            }
        }
        Ok(())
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

pub fn permit_step(proof: &Proof, step: &Step) -> std::result::Result<(), String> {
    let has = |kind, id| proof.resources.contains(&Resource::new(kind, id));
    let allowed = match step {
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
        Step::UploadDataWorker {
            name,
            bucket,
            database,
            backup,
            mail_import,
            ingest_runtime,
            publisher,
            scaleway_compute,
            digitalocean_compute,
            ..
        } => {
            has(Kind::Worker, name)
                && has(Kind::Bucket, bucket)
                && has(Kind::Database, database)
                && backup.is_none()
                && !*mail_import
                && ingest_runtime.is_none()
                && publisher.is_none()
                && scaleway_compute.is_none()
                && digitalocean_compute.is_none()
        }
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
) -> std::result::Result<(), String> {
    let owns = |kind: Kind, id: &str| proof.resources.contains(&Resource::new(kind, id));
    let data_bucket = crate::data_store::store_name(record);
    let data = |name: &str| name == data_bucket && owns(Kind::Bucket, name);
    let db = |name: &str| name == data_bucket && owns(Kind::Database, name);
    let allowed = match step {
        Step::UploadWorker {
            name,
            bucket,
            mounts,
            data: inline,
            replaces,
            ..
        } => {
            *replaces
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
            ingest_runtime,
            publisher,
            ..
        } => {
            *replaces
                && name == &data_bucket
                && owns(Kind::Worker, name)
                && data(bucket)
                && db(database)
                && owner.runtime.is_none()
                && ingest_runtime.is_none()
                && publisher.as_ref().is_none_or(|publisher| {
                    publisher.account == proof.account_id && publisher.bucket == *bucket
                })
        }
        Step::EnableWorkersDev { name } => owns(Kind::Worker, name),
        Step::Migrate { database, .. } | Step::WriteEmailConfig { database, .. } => db(database),
        Step::SetMultipartLifecycle { bucket } => data(bucket),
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
                && slot
                    .strip_prefix(&super::data_publisher::slot_prefix(&record.id))
                    .is_some_and(|suffix| lowercase_hex(suffix, 24))
        }
        _ => false,
    };
    allowed.then_some(()).ok_or_else(|| {
        "The incumbent plan needs an operation outside its existing owned footprint.".into()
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
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The linked OAuth grant is unavailable."))?;
    let memberships = pigeon_core::cloudflare::call(
        token,
        worker::Method::Get,
        "/memberships?status=accepted&per_page=50",
        None,
    )
    .await
    .map_err(|_| {
        bad("Cloudflare administrator membership could not be verified with this OAuth grant.")
    })?;
    if !provider_admin(&memberships, account_id) {
        return Err(bad(
            "Cloudflare did not confirm administrator membership in this exact account.",
        ));
    }
    Ok(json!({"instance":instance,"account":account_id,"scope":"Shared Sites"}))
}
