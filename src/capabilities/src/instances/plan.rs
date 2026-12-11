//! What an instance's resources in its linked account need, worked out from what is there and
//! what pigeon made (its ledger). Pure: the capability observes, this decides, the capability
//! applies. Anything with pigeon's name that pigeon did not make is a conflict and is never
//! touched; nothing here deletes.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::record::{AccountRef, Instance, Rules};

/// The R2 binding the site Worker reads its bucket through.
pub const SITE_BINDING: &str = "SITE";
/// The site Worker's compatibility date.
pub const COMPATIBILITY_DATE: &str = "2026-11-01";
/// The site Worker: serves `live`'s manifest from the bucket.
pub const SITE_WORKER: &str = include_str!("site_worker.js");
pub const ORIGIN_KEY_BINDING: &str = "PIGEON_ORIGIN_KEY";

pub fn protected_site_worker() -> String {
    format!(
        "{}\n{}",
        SITE_WORKER.replacen("export default {", "const site = {", 1),
        include_str!("site_origin.js")
    )
}

/// What pigeon made in an instance's account, kept in the Directory under [`ledger_key`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Ledger {
    /// Buckets pigeon created.
    #[serde(default)]
    pub buckets: Vec<String>,
    /// Buckets created by the incumbent Jobs audit provisioning step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs_audit_buckets: Vec<String>,
    /// Workers pigeon uploaded, with the digest of what it last uploaded.
    #[serde(default)]
    pub workers: Vec<(String, String)>,
    /// Site Workers that were first installed as protected origins.
    #[serde(default)]
    pub protected_workers: Vec<String>,
    /// Buckets that were first created for a protected site.
    #[serde(default)]
    pub protected_buckets: Vec<String>,
    /// Hostnames pigeon attached to its Worker as custom domains in the linked account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    /// Platform subdomains pigeon attached to the sites Worker for this instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subdomains: Vec<String>,
    /// Secrets Stores pigeon created in the linked account for the `secrets` capability (M4).
    /// Retire leaves them: they hold the person's secrets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets_stores: Vec<String>,
    /// D1 databases pigeon created for the data store (docs/plans/email.md). Never deleted by a
    /// plan: they hold the record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    /// Queues pigeon created for the data store's backup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queues: Vec<String>,
    /// The already queued inventory generation for Data backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_inventory: Option<String>,
    /// How many owner-approved rescans of the Data backup have been queued
    /// (`instance_plan {data_backup_rescan: true}`); 0 keeps the first generation
    /// (`data_plan::backup_generation_at`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub backup_rescans: u32,
    /// Zones pigeon turned Email Routing on for, and whose catch-all it set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub email_zones: Vec<String>,
    /// The exact tenant zone IDs whose catch-all the plan successfully configured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenant_catch_alls: Vec<String>,
    /// Literal Email Routing rules pigeon created, as `(zone_id, rule_id)` pairs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub email_rules: Vec<(String, String)>,
    /// The multipart publisher token pigeon minted (`data.multipart_mint`): its id, never its
    /// value (docs/plans/multipart-enable.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multipart: Option<super::data_mint::Minted>,
    /// Earlier minted tokens, by id, that a plan binding the current one revokes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multipart_retired: Vec<String>,
    /// Every mint and revoke, newest last (at most [`super::data_mint::AUDIT_KEPT`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multipart_audit: Vec<super::data_mint::AuditLine>,
    /// The verify report (its digest) whose Data bucket an apply started emptying
    /// (docs/plans/data-dehydrate.md), so a plan after a stopped apply resumes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dehydrating: Option<String>,
}

/// The Directory key of instance `id`'s ledger.
pub fn ledger_key(id: &str) -> String {
    format!("ledger:{id}")
}

/// What is there now, read from the account.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Observed {
    pub account_id: String,
    pub bucket_exists: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount_buckets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_mounts: Vec<String>,
    pub worker_exists: bool,
    /// Whether the Worker's workers.dev address is on; `None` when there is no Worker.
    pub workers_dev: Option<bool>,
    /// The account's workers.dev subdomain, if it has one.
    pub account_subdomain: Option<String>,
    /// Each Domain target's hostname: its zone's id (if the zone is in the account) and the
    /// Worker its custom domain serves now, if any.
    #[serde(default)]
    pub domains: Vec<SeenDomain>,
    /// Each Subdomain target as the platform's own account has it.
    #[serde(default)]
    pub subdomains: Vec<SeenSubdomain>,
}

/// A Subdomain target's hostname in the platform's zone, as the platform's account has it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SeenSubdomain {
    /// Such as `incumbent-a.pigeon.dev`.
    pub hostname: String,
    /// The platform zone's id, when it is found.
    pub zone_id: Option<String>,
    /// The Worker that serves platform subdomains by host (pigeon-sites).
    pub worker: String,
    /// The Worker its custom domain serves now, if any.
    pub service: Option<String>,
    /// The upstream kept for it (`subdomain:{hostname}`), if any.
    pub upstream: Option<String>,
}

/// The Directory key of a subdomain's upstream, which the platform serves it from.
pub fn subdomain_key(hostname: &str) -> String {
    format!("subdomain:{}", hostname.to_ascii_lowercase())
}

/// The instance Worker's workers.dev address, which a subdomain is served from.
pub fn upstream_for(worker: &str, account_subdomain: &str) -> String {
    format!("https://{worker}.{account_subdomain}.workers.dev")
}

/// A Domain target's hostname as the account has it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SeenDomain {
    pub hostname: String,
    pub zone_id: Option<String>,
    pub service: Option<String>,
}

/// One step of a plan.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    /// Already as it should be.
    Ok {
        what: String,
        name: String,
    },
    /// Provision a new private Jobs audit destination for a reviewed incumbent.
    CreateJobsAuditBucket {
        name: String,
    },
    /// Create the R2 bucket.
    CreateBucket {
        name: String,
        jurisdiction: Option<String>,
        #[serde(default, skip_serializing_if = "is_public")]
        protected: bool,
    },
    /// Upload the site Worker, bound to the bucket (a new Worker, or a new version of pigeon's).
    /// An instance with redirects and no site has no bucket: its Worker answers its redirects
    /// alone.
    UploadWorker {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bucket: Option<String>,
        jurisdiction: Option<String>,
        module: String,
        replaces: bool,
        /// Used to bind the protected origin key to this specific endpoint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// The redirect map (`redirects::config`) the Worker reads, when the instance has
        /// redirects; absent otherwise, so plans without them read as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redirects: Option<String>,
        /// The data store this Worker runs inline (docs/plans/linked-data.md): the data
        /// Worker's build and the store's names, uploaded beside the site module. Absent
        /// otherwise, so plans without an inline store read as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<InlineData>,
        /// Why it is uploaded again when nothing else about it changed, such as the store's
        /// address having moved (`data_plan::reach_moved`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mounts: Vec<super::site_mount::Mount>,
    },
    /// Record that the linked Worker now serves this exact mount.
    RegisterSiteMount {
        mount: super::site_mount::Mount,
    },
    /// Turn on the Worker's workers.dev address, the preview.
    EnableWorkersDev {
        name: String,
    },
    /// Serve a hostname from the Worker as a Workers Custom Domain; Cloudflare makes its DNS
    /// record and certificate.
    AttachDomain {
        hostname: String,
        zone_id: String,
        worker: String,
    },
    /// Record in the ledger a custom domain the account already serves from the instance's own
    /// Worker, one pigeon uploaded, so later ownership checks (shared Sites conversion) see it.
    /// Attached before the ledger kept domains, or by hand: the apply only re-reads it.
    AdoptDomain {
        hostname: String,
        worker: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<super::tenancy::evidence::DomainEvidence>,
    },
    /// Stop serving a hostname the instance holds and its record no longer names
    /// (`instance_plan {release: [...]}`; docs/plans/tenant-zone-ownership.md): delete exactly
    /// the custom domain `provider_id`, which still serves the instance's `worker` in `zone_id`,
    /// then forget it. With no attachment, none of the instance's Workers serves it any more:
    /// it is only forgotten.
    ReleaseDomain {
        hostname: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<Release>,
    },
    /// Give up a mail zone the instance holds and its record no longer names: nothing in the
    /// account changes (its Email Routing and catch-all stay for whoever takes the zone), and
    /// the instance stops holding it, with its literal rules.
    ReleaseMailZone {
        zone: String,
        zone_id: String,
    },
    /// Serve a platform subdomain, in the platform's own account, from the sites Worker, which
    /// passes it through to the instance Worker's workers.dev address.
    AttachSubdomain {
        hostname: String,
        zone_id: String,
        worker: String,
        upstream: String,
    },
    /// Something with pigeon's name that pigeon did not make: left alone, and the plan stops.
    Conflict {
        what: String,
        name: String,
        why: String,
    },
    /// Upload a capability's own Worker into the linked account (capability scoping, M5):
    /// `<instance>-<capability>`, which the instance Worker then reaches through a Service
    /// Binding named `binding`. Recorded in the ledger as pigeon's, so retire removes it.
    UploadCapabilityWorker {
        capability: String,
        name: String,
        binding: String,
        module: String,
        replaces: bool,
    },
    /// Create the linked account's Secrets Store, for the `secrets` capability its record
    /// enables (capability scoping, M4).
    CreateSecretsStore {
        name: String,
    },
    /// Something only the person can do first.
    Blocked {
        why: String,
    },
    /// There, but not the plan's to change: a platform-owned Worker that the home instance
    /// names. Left alone, and the plan goes on.
    Keep {
        what: String,
        name: String,
        why: String,
    },
    // ---- The data store and email (docs/plans/email.md, "Plan steps"; `data_plan`). ----
    /// Create the data store's D1 database.
    CreateDatabase {
        name: String,
    },
    /// Apply the data store's migrations not yet applied, by id, in order.
    Migrate {
        database: String,
        migrations: Vec<String>,
    },
    /// Reclaim an exact reviewed set of legacy derived tables after catalog cutover.
    DropLegacyCatalog {
        database: String,
        database_id: String,
        catalog_id: String,
        tables: Vec<String>,
    },
    /// Live capacity display. Its measurements can change while an approval waits.
    DataCapacity {
        database: String,
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        used_bytes: Option<u64>,
        warn: bool,
    },
    /// Upload the data Worker from its build artifact (`artifact`, its digest) with its
    /// bindings, then turn on its workers.dev address; `module` is the digest of both, which
    /// the ledger keeps.
    UploadDataWorker {
        name: String,
        artifact: String,
        bucket: String,
        database: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catalog: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mail_import: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mail_import_audit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ingest_runtime: Option<pigeon_ingest::container_job::Runtime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        publisher: Option<super::data_publisher::Publisher>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scaleway_compute: Option<crate::ingest::scaleway_compute::Registry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digitalocean_compute: Option<Box<crate::ingest::digitalocean_compute::Registry>>,
        /// The backup rescan whose inventory generation it binds (`data_plan::
        /// backup_generation_at`); none for the first generation, so a never-rescanned
        /// backup's step is as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_rescan: Option<u32>,
        /// The store's dehydrate binding (docs/plans/data-dehydrate.md): `frozen` refuses
        /// writes, `dehydrated` binds no R2 bucket. None while the store is not being
        /// dehydrated, so its step is as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dehydrate: Option<pigeon_ingest::dehydrate::Binding>,
        /// The approved Data export it binds (docs/plans/data-export.md): its bucket, mode and
        /// generation. None without `data.export`, so the step is as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        export: Option<Box<pigeon_ingest::export::Binding>>,
        module: String,
        replaces: bool,
        /// Why it is uploaded again when nothing else about it changed, such as the store's
        /// address having moved (`data_plan::reach_moved`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    // ---- Dehydrating the store (docs/plans/data-dehydrate.md). ----
    /// Delete every object of the Data bucket, whose B2 backup a verify run proved complete:
    /// the approval binds the report's digest, the count and newest upload it saw (which the
    /// bucket still has), the manifest's digest and the shortest lock. `resumes` when an
    /// earlier apply already deleted some of them.
    EmptyDataBucket {
        bucket: String,
        objects: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        newest_uploaded_ms: Option<u64>,
        report: String,
        verified_ms: u64,
        manifest: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retain_until_ms: Option<u64>,
        backup: String,
        /// The store's D1 databases, which are not in B2 and are kept.
        databases: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resumes: bool,
    },
    /// Delete the emptied Data bucket.
    DeleteDataBucket {
        bucket: String,
    },
    /// Record the store as `dehydrated`, with its verify run's report and manifest.
    MarkDehydrated {
        report: String,
        manifest: pigeon_ingest::dehydrate::ManifestRef,
    },
    /// Write the email handler's configuration row (its digest) into the store's D1.
    WriteEmailConfig {
        database: String,
        digest: String,
    },
    /// Create a queue, consumed by the data Worker when `consumer` names it.
    CreateQueue {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        consumer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dead_letter: Option<String>,
    },
    /// Send the bucket's object-create events to a queue.
    ConfigureBackupConsumer {
        queue: String,
        worker: String,
        dead_letter: String,
    },
    QueueBackupInventory {
        queue: String,
        generation: String,
        /// The rescan this generation belongs to; none for the first inventory. The ledger
        /// takes it only once the kickoff is queued.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rescan: Option<u32>,
    },
    /// Replays retained ingest manifests into the private Data browse projection.
    StartBrowseBackfill,
    AddBucketNotification {
        bucket: String,
        queue: String,
    },
    /// Keep pigeon's lifecycle rule on the Data bucket: abort incomplete multipart uploads
    /// after 7 days; its other rules are kept (docs/plans/multipart-enable.md).
    SetMultipartLifecycle {
        bucket: String,
    },
    /// Remove an earlier multipart publisher credential's Secrets Store slot, once the
    /// current one is bound.
    RemovePublisherSlot {
        store: String,
        id: String,
        slot: String,
    },
    /// Mint the bucket-scoped R2 token for the multipart publisher (`data.multipart_mint`) and
    /// write its credential to the publisher slot in `store`. Its only policy is R2 object
    /// read and write on exactly `bucket` (`data_mint::allowed_policy`).
    MintPublisherToken {
        bucket: String,
        store: String,
    },
    /// Revoke an earlier minted publisher token, once the current one is bound.
    RevokePublisherToken {
        token: String,
        bucket: String,
    },
    /// Waits on the person; shown, and the plan goes on without it.
    Pending {
        what: String,
        why: String,
    },
    /// Delete one stale record of an old mail provider, exactly as shown.
    RemoveStaleDns {
        zone_id: String,
        id: String,
        name: String,
        kind: String,
        content: String,
        why: String,
    },
    /// Turn Email Routing on for a zone: Cloudflare adds its MX, SPF and DKIM records, each
    /// listed in `adds` as Cloudflare names them (absent when it named none).
    EnableEmailRouting {
        zone: String,
        zone_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        adds: Vec<String>,
    },
    /// Point the zone's catch-all rule at the data Worker.
    SetCatchAll {
        zone: String,
        zone_id: String,
        worker: String,
    },
    /// Create one literal recipient rule in the governing zone. Never replaces another rule.
    CreateEmailRule {
        zone: String,
        zone_id: String,
        domain: String,
        address: String,
        worker: String,
    },
    /// Add a forward destination address to the account; Cloudflare emails it a link.
    AddDestination {
        email: String,
    },
}

/// The custom domain a [`Step::ReleaseDomain`] deletes: the instance's Worker it serves, its
/// zone and Cloudflare's id for it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub worker: String,
    pub zone_id: String,
    pub provider_id: String,
}

/// The data store an instance Worker runs inline (docs/plans/linked-data.md): the data
/// Worker's build (`artifact`, its digest), its bucket, D1 database and backup bucket.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InlineData {
    pub artifact: String,
    pub bucket: String,
    pub database: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_config: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mail_import: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_import_audit: Option<String>,
    /// Why the instance Worker must be uploaded again for core to reach the store
    /// (`data_plan::reach_moved`). Never serialized, so it stays out of the Worker's digest.
    #[serde(skip)]
    pub reach: Option<String>,
}

/// The module that composes the instance Worker with an inline data store: the site module and
/// the data Worker's build behind one `fetch`, `email` and `queue`.
pub const DATA_INLINE_MODULE: &str = include_str!("data_inline.js");

/// The composing module for a data build whose main module is `main` (such as `index.js`).
pub fn data_inline_module(main: &str) -> String {
    DATA_INLINE_MODULE.replace("\"./index.js\"", &format!("\"./{main}\""))
}

/// The digest of what is uploaded as the instance Worker once an inline data store is added:
/// `module` as it is when there is none, so every other instance keeps its digest.
pub fn with_inline(module: &str, data: Option<&InlineData>) -> String {
    match data {
        None => module.to_string(),
        Some(d) => pigeon_core::oauth::hash(
            &json!({
                "module": module,
                "data_module": DATA_INLINE_MODULE,
                "data": d,
                "bindings": ["DATA", "DB", "INSTANCE", "DATA_KEY"],
                "compatibility_date": COMPATIBILITY_DATE,
            })
            .to_string(),
        ),
    }
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

fn is_public(protected: &bool) -> bool {
    !protected
}

impl Step {
    /// Whether applying it changes the account.
    pub fn changes(&self) -> bool {
        matches!(
            self,
            Step::CreateBucket { .. }
                | Step::CreateJobsAuditBucket { .. }
                | Step::UploadWorker { .. }
                | Step::RegisterSiteMount { .. }
                | Step::CreateSecretsStore { .. }
                | Step::CreateDatabase { .. }
                | Step::Migrate { .. }
                | Step::DropLegacyCatalog { .. }
                | Step::UploadDataWorker { .. }
                | Step::EmptyDataBucket { .. }
                | Step::DeleteDataBucket { .. }
                | Step::MarkDehydrated { .. }
                | Step::WriteEmailConfig { .. }
                | Step::CreateQueue { .. }
                | Step::ConfigureBackupConsumer { .. }
                | Step::QueueBackupInventory { .. }
                | Step::StartBrowseBackfill
                | Step::AddBucketNotification { .. }
                | Step::SetMultipartLifecycle { .. }
                | Step::RemovePublisherSlot { .. }
                | Step::MintPublisherToken { .. }
                | Step::RevokePublisherToken { .. }
                | Step::RemoveStaleDns { .. }
                | Step::EnableEmailRouting { .. }
                | Step::SetCatchAll { .. }
                | Step::CreateEmailRule { .. }
                | Step::AddDestination { .. }
                | Step::UploadCapabilityWorker { .. }
                | Step::EnableWorkersDev { .. }
                | Step::AttachDomain { .. }
                | Step::AdoptDomain { .. }
                | Step::AttachSubdomain { .. }
                | Step::ReleaseDomain { .. }
                | Step::ReleaseMailZone { .. }
        )
    }

    /// Whether it stops the plan from being applied.
    pub fn stops(&self) -> bool {
        matches!(self, Step::Conflict { .. } | Step::Blocked { .. })
    }

    /// Whether it is a capability left alone until the instance is re-linked with a scope it
    /// needs (`linked::capability_refusal`).
    pub fn awaits_relink(&self) -> bool {
        matches!(self, Step::Keep { what, .. } if what == "capability")
    }

    /// How the person is shown it (docs/plans/plan-changes-only.md): `stop` when it stops the
    /// plan, `unchanged` when it is already in place, `notice` when it waits on the person or is
    /// left alone, and `change` otherwise, so a step of a new type is shown, never hidden.
    pub fn kind(&self) -> &'static str {
        match self {
            s if s.stops() => "stop",
            Step::Ok { .. } => "unchanged",
            Step::Pending { .. } | Step::Keep { .. } | Step::DataCapacity { .. } => "notice",
            _ => "change",
        }
    }
}

/// The digest of what is uploaded as the Worker: its module, compatibility date and binding.
pub fn module_digest(bucket: &str, jurisdiction: Option<&str>) -> String {
    pigeon_core::oauth::hash(
        &json!({
            "module": SITE_WORKER,
            "compatibility_date": COMPATIBILITY_DATE,
            "binding": SITE_BINDING,
            "bucket": bucket,
            "jurisdiction": jurisdiction,
        })
        .to_string(),
    )
}

/// What in the platform's own account belongs to the platform, not to the home instance: the
/// Workers in its footprint and the hostnames it serves. A plan never uploads, attaches or turns
/// on workers.dev for any of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlatformOwned {
    /// Such as `pigeon-platform`, `pigeon-sites`, the gateways, `proxy` and `ai-agents`.
    pub workers: Vec<String>,
    /// The platform zone's apex and its reserved hostnames, such as `platform.pigeon.dev`.
    pub hosts: Vec<String>,
    /// The platform zone's apex, such as `pigeon.dev`: platform-owned, and kept as it is when the
    /// home instance's landing or branding site names it.
    pub apex: String,
}

impl PlatformOwned {
    /// Whether Worker `name` is the platform's.
    pub fn worker(&self, name: &str) -> bool {
        self.workers.iter().any(|w| w == name)
    }

    /// Whether `hostname` is the platform's, ignoring ASCII case.
    pub fn host(&self, hostname: &str) -> bool {
        self.hosts.iter().any(|h| h.eq_ignore_ascii_case(hostname))
    }
}

/// What is platform-owned for `instance`, from the reserved names `rules` carries (themselves
/// derived from every capability's footprint). `None` for a linked instance: nothing in a linked
/// account is the platform's.
pub fn platform_owned(instance: &Instance, rules: &Rules) -> Option<PlatformOwned> {
    if instance.account != AccountRef::Home {
        return None;
    }
    let mut workers = rules.reserved_workers.to_vec();
    workers.push(rules.platform_worker.to_string());
    workers.push(super::SITES_WORKER.to_string());
    workers.retain(|w| !w.is_empty());
    workers.sort();
    workers.dedup();
    Some(PlatformOwned {
        workers,
        hosts: super::record::platform_hosts(rules),
        apex: rules.platform_zone.to_ascii_lowercase(),
    })
}

/// Why a platform-owned name is left alone.
pub const PLATFORM_OWNED: &str = "platform-owned: the platform deploys it, never an instance plan";

/// `step` as the home instance may take it: anything that would upload, attach or turn on
/// workers.dev for a platform-owned Worker or hostname is kept or blocked, never an action.
fn guard(step: Step, owned: &PlatformOwned) -> Step {
    let keep = |what: &str, name: &str| Step::Keep {
        what: what.into(),
        name: name.into(),
        why: PLATFORM_OWNED.into(),
    };
    let blocked = |name: &str| Step::Blocked {
        why: format!("{name} is {PLATFORM_OWNED}"),
    };
    let named_host = |what: &str| what == "custom domain" || what == "subdomain";
    let named_worker = |what: &str| what == "worker" || what == "workers.dev";
    match &step {
        Step::UploadWorker { name, .. } if owned.worker(name) => keep("worker", name),
        Step::EnableWorkersDev { name } if owned.worker(name) => keep("workers.dev", name),
        Step::Ok { what, name } | Step::Conflict { what, name, .. }
            if named_worker(what) && owned.worker(name) =>
        {
            keep(what, name)
        }
        Step::Ok { what, name } | Step::Conflict { what, name, .. }
            if named_host(what) && owned.host(name) =>
        {
            blocked(name)
        }
        Step::AttachDomain {
            hostname, worker, ..
        }
        | Step::AttachSubdomain {
            hostname, worker, ..
        } => {
            if owned.host(hostname) {
                blocked(hostname)
            } else if owned.worker(worker) {
                blocked(&format!("{hostname}'s Worker {worker}"))
            } else {
                step
            }
        }
        // The home instance's credential (`instance_home`) holds no Workers-scripts write: the
        // platform deploys Workers, never an instance plan, even one the home instance names.
        Step::UploadWorker { name, .. } | Step::EnableWorkersDev { name } => Step::Blocked {
            why: format!("Worker {name}: {NO_SCRIPTS}"),
        },
        _ => step,
    }
}

/// Why the home instance's plan never uploads a Worker or turns on its workers.dev address.
pub const NO_SCRIPTS: &str = "the home instance's credential (instance_home) holds no \
                              Workers-scripts write; the platform deploys Workers, never an \
                              instance plan";

/// The custom domain step for `hostname`, a Domain target of the home instance's `site`, when
/// what is platform-owned decides it: the apex of a landing or branding site is kept (the
/// platform's Worker serves it); any other platform host, or any host the platform's Worker
/// would serve, is blocked. `None` when the ordinary domain step applies.
fn home_domain(
    site: &super::record::SiteRecord,
    hostname: &str,
    worker: &str,
    owned: &PlatformOwned,
) -> Option<Step> {
    if site.home_page() && hostname.eq_ignore_ascii_case(&owned.apex) {
        return Some(Step::Keep {
            what: "custom domain".into(),
            name: hostname.to_string(),
            why: PLATFORM_OWNED.into(),
        });
    }
    if owned.host(hostname) {
        return Some(Step::Blocked {
            why: format!("{hostname} is {PLATFORM_OWNED}"),
        });
    }
    owned.worker(worker).then(|| Step::Blocked {
        why: format!("{hostname}'s Worker {worker} is {PLATFORM_OWNED}"),
    })
}

/// Why the home instance's `steps` may not be applied, checked again just before applying: a
/// step that stops the plan, or a change naming anything platform-owned, or any change but a
/// bucket or a custom domain (the only things `instance_home` may make). `None` when they may.
/// Fails closed: without the platform-owned set, nothing is applied.
pub fn home_refusal(steps: &[Step], owned: Option<&PlatformOwned>) -> Option<String> {
    let Some(owned) = owned else {
        return Some("what is platform-owned is not known, so nothing is applied".into());
    };
    if let Some(Step::Blocked { why } | Step::Conflict { why, .. }) =
        steps.iter().find(|s| s.stops())
    {
        return Some(format!("something is in the way: {why}"));
    }
    for step in steps.iter().filter(|s| s.changes()) {
        let touches = match step {
            Step::CreateBucket { .. } => None,
            Step::AttachDomain {
                hostname, worker, ..
            } if owned.host(hostname) || owned.worker(worker) => Some(hostname.as_str()),
            Step::AttachDomain { .. } => None,
            Step::UploadWorker { name, .. }
            | Step::EnableWorkersDev { name }
            | Step::UploadCapabilityWorker { name, .. } => Some(name.as_str()),
            Step::AttachSubdomain { hostname, .. } => Some(hostname.as_str()),
            _ => None,
        };
        if let Some(name) = touches {
            return Some(format!(
                "the plan would change {name}, which the home instance may not: it is \
                 platform-owned or needs Workers-scripts write"
            ));
        }
    }
    None
}

/// The plan for `instance` given what is there and its ledger. An instance with no site or no
/// Worker needs nothing. The home instance's plan also needs `owned`, what is the platform's
/// ([`platform_owned`]): without it, its plan is blocked.
pub fn plan(
    instance: &Instance,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
) -> Vec<Step> {
    plan_with(instance, seen, ledger, owned, None)
}

/// [`plan`], with the data store the instance Worker runs inline (`data_plan::inline`): its
/// upload carries the store, and its workers.dev address is turned on, which core reaches the
/// store at. Never for home, whose Worker is the platform's.
pub fn plan_with(
    instance: &Instance,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    data: Option<&InlineData>,
) -> Vec<Step> {
    if instance.account != AccountRef::Home {
        return wanted(instance, seen, ledger, None, data);
    }
    let Some(owned) = owned else {
        return vec![Step::Blocked {
            why: "the home instance's plan needs what is platform-owned, and it was not given"
                .into(),
        }];
    };
    wanted(instance, seen, ledger, Some(owned), None)
        .into_iter()
        .map(|s| guard(s, owned))
        .collect()
}

/// The plan's steps before the home instance's guard. `owned` is given for the home instance
/// alone: its custom domains are decided by [`home_domain`] first.
fn wanted(
    instance: &Instance,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    data: Option<&InlineData>,
) -> Vec<Step> {
    let steps = wanted_steps(instance, seen, ledger, owned, data);
    match instance.worker.as_deref() {
        Some(worker) if owned.is_none() && !instance.shared_sites => {
            adopt_served_domains(steps, ledger, worker)
        }
        _ => steps,
    }
}

/// Turn each custom domain already served by `worker` but missing from the ledger into an
/// [`Step::AdoptDomain`], when pigeon uploaded that Worker (it is in the ledger). A Worker
/// pigeon never uploaded leaves its domains alone: they are not pigeon's to claim.
fn adopt_served_domains(steps: Vec<Step>, ledger: &Ledger, worker: &str) -> Vec<Step> {
    if !ledger.workers.iter().any(|(name, _)| name == worker) {
        return steps;
    }
    steps
        .into_iter()
        .map(|step| match step {
            Step::Ok { what, name }
                if what == "custom domain" && !ledger.domains.contains(&name) =>
            {
                Step::AdoptDomain {
                    hostname: name,
                    worker: worker.into(),
                    attachment: None,
                }
            }
            step => step,
        })
        .collect()
}

fn wanted_steps(
    instance: &Instance,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    data: Option<&InlineData>,
) -> Vec<Step> {
    let Some(worker) = instance.worker.as_deref() else {
        return Vec::new();
    };
    let mounts = super::site_mount::configured(instance);
    if mounts.is_empty() {
        return wanted_site(instance, worker, seen, ledger, owned, data, &[]);
    }
    if owned.is_some() {
        return vec![Step::Blocked {
            why: "path mounts require a linked account".into(),
        }];
    }
    let mut steps: Vec<_> = mounts.iter().map(|mount| {
        let name = mount.bucket.clone();
        if !seen.mount_buckets.contains(&name) {
            Step::CreateBucket { name, jurisdiction: mount.jurisdiction.clone(), protected: true }
        } else if ledger.protected_buckets.contains(&name) {
            Step::Ok { what: "private mount bucket".into(), name }
        } else {
            Step::Conflict { what: "path mount bucket".into(), name,
                why: "a bucket with this name exists, and pigeon did not create it for a private site".into() }
        }
    }).collect();
    steps.extend(wanted_site(
        instance, worker, seen, ledger, owned, data, &mounts,
    ));
    let mut hosts = std::collections::BTreeSet::new();
    for mount in &mounts {
        if !instance
            .redirects
            .iter()
            .any(|redirect| redirect.host == mount.hostname)
            && hosts.insert(&mount.hostname)
        {
            steps.push(domain_step(seen, &mount.hostname, worker));
        }
    }
    steps.extend(
        mounts
            .into_iter()
            .filter(|mount| {
                !seen
                    .applied_mounts
                    .contains(&super::site_mount::applied_key(
                        &mount.hostname,
                        &mount.segment,
                    ))
            })
            .map(|mount| Step::RegisterSiteMount { mount }),
    );
    steps
}

fn wanted_site(
    instance: &Instance,
    worker: &str,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    data: Option<&InlineData>,
    mounts: &[super::site_mount::Mount],
) -> Vec<Step> {
    let redirects = super::redirects::config(instance);
    let Some(site) = instance
        .sites
        .iter()
        .find(|site| site.path_mount().is_none())
    else {
        return if redirects.is_some() || !mounts.is_empty() {
            redirect_only(
                instance,
                worker,
                redirects.unwrap_or_else(|| "{}".into()),
                seen,
                ledger,
                owned,
                data,
                mounts,
            )
        } else {
            Vec::new()
        };
    };
    let protected = site.auth.as_deref() == Some("passkey");
    if protected && instance.sites.len() != 1 {
        return vec![Step::Blocked {
            why: "a protected origin needs a dedicated instance with one site".into(),
        }];
    }
    let protected_worker = ledger.protected_workers.iter().any(|name| name == worker);
    let protected_bucket = ledger.protected_buckets.contains(&site.bucket);
    if (protected
        && ((seen.worker_exists && !protected_worker) || (seen.bucket_exists && !protected_bucket)))
        || (!protected && (protected_worker || protected_bucket))
    {
        return vec![Step::Blocked {
            why: "switching origin visibility needs a new Worker and a dedicated private bucket"
                .into(),
        }];
    }
    let origin = if protected {
        let Some(subdomain) = seen.account_subdomain.as_deref() else {
            return vec![Step::Blocked {
                why: "the linked account needs a workers.dev subdomain for the protected origin"
                    .into(),
            }];
        };
        Some(upstream_for(worker, subdomain))
    } else {
        None
    };
    let bucket = site.bucket.as_str();
    let jurisdiction = site.jurisdiction.clone();
    let mut steps = Vec::new();

    let bucket_ours = ledger.buckets.iter().any(|b| b == bucket);
    steps.push(match (seen.bucket_exists, bucket_ours) {
        (false, _) => Step::CreateBucket {
            name: bucket.into(),
            jurisdiction: jurisdiction.clone(),
            protected,
        },
        (true, true) => Step::Ok {
            what: "bucket".into(),
            name: bucket.into(),
        },
        (true, false) => Step::Conflict {
            what: "bucket".into(),
            name: bucket.into(),
            why: "a bucket with this name exists, and pigeon did not create it".into(),
        },
    });

    let module = if let Some(upstream) = origin.as_deref() {
        pigeon_core::oauth::hash(
            &json!({
                "public_module": module_digest(bucket, jurisdiction.as_deref()),
                "protected_module": protected_site_worker(),
                "origin_key": ORIGIN_KEY_BINDING,
                "origin_key_from": pigeon_core::site_auth::SITE_KEY,
                "instance": instance.id,
                "site": site.name,
                "upstream": upstream,
            })
            .to_string(),
        )
    } else {
        module_digest(bucket, jurisdiction.as_deref())
    };
    let module = with_redirects(Some(&module), redirects.as_deref());
    let module = with_services(&module, &services(instance));
    let module = with_mounts(with_inline(&module, data), mounts);
    let reach = data.and_then(|d| d.reach.clone());
    let uploaded = ledger
        .workers
        .iter()
        .find(|(n, _)| n == worker)
        .map(|(_, d)| d.as_str());
    steps.push(match (seen.worker_exists, uploaded) {
        (false, _) => Step::UploadWorker {
            name: worker.into(),
            bucket: Some(bucket.into()),
            jurisdiction: jurisdiction.clone(),
            module: module.clone(),
            replaces: false,
            origin: origin.clone(),
            redirects: redirects.clone(),
            data: data.cloned(),
            mounts: mounts.to_vec(),
            reason: None,
        },
        (true, Some(d)) if d == module && reach.is_none() => Step::Ok {
            what: "worker".into(),
            name: worker.into(),
        },
        (true, Some(_)) => Step::UploadWorker {
            name: worker.into(),
            bucket: Some(bucket.into()),
            jurisdiction: jurisdiction.clone(),
            module: module.clone(),
            replaces: true,
            origin,
            redirects: redirects.clone(),
            data: data.cloned(),
            mounts: mounts.to_vec(),
            reason: reach,
        },
        (true, None) => Step::Conflict {
            what: "worker".into(),
            name: worker.into(),
            why: "a Worker with this name exists, and pigeon did not upload it".into(),
        },
    });

    let previews = site
        .targets
        .iter()
        .any(|t| matches!(t, super::record::Target::Preview));
    if previews || protected || data.is_some() {
        steps.push(workers_dev(seen, worker));
    }
    for target in &site.targets {
        let super::record::Target::Domain { hostname } = target else {
            continue;
        };
        if let Some(step) = owned.and_then(|o| home_domain(site, hostname, worker, o)) {
            steps.push(step);
            continue;
        }
        steps.push(domain_step(seen, hostname, worker));
    }
    steps.extend(redirect_domains(instance, worker, seen, owned));
    for seen_sub in &seen.subdomains {
        if owned.is_some_and(|o| o.worker(&seen_sub.worker)) {
            steps.push(Step::Blocked {
                why: format!(
                    "{}'s Worker {} is {PLATFORM_OWNED}",
                    seen_sub.hostname, seen_sub.worker
                ),
            });
            continue;
        }
        let upstream = seen
            .account_subdomain
            .as_deref()
            .map(|a| upstream_for(worker, a));
        steps.push(match (&seen_sub.service, &seen_sub.zone_id, upstream) {
            (_, _, None) => Step::Blocked {
                why: format!(
                    "{} is served from the instance's workers.dev address, and the account has \
                     no workers.dev subdomain yet",
                    seen_sub.hostname
                ),
            },
            (Some(s), _, _) if *s != seen_sub.worker => Step::Conflict {
                what: "subdomain".into(),
                name: seen_sub.hostname.clone(),
                why: format!("it is already served by Worker {s}"),
            },
            (Some(_), _, Some(u)) if seen_sub.upstream.as_deref() == Some(u.as_str()) => Step::Ok {
                what: "subdomain".into(),
                name: seen_sub.hostname.clone(),
            },
            (_, None, _) => Step::Blocked {
                why: format!(
                    "the platform's zone for {} was not found",
                    seen_sub.hostname
                ),
            },
            (_, Some(z), Some(u)) => Step::AttachSubdomain {
                hostname: seen_sub.hostname.clone(),
                zone_id: z.clone(),
                worker: seen_sub.worker.clone(),
                upstream: u,
            },
        });
    }
    steps
}

/// The step for custom domain `hostname` on `worker`, from what the account has: unchanged when
/// the Worker serves it, a conflict when another does, attached when its zone is in the account,
/// else blocked.
fn domain_step(seen: &Observed, hostname: &str, worker: &str) -> Step {
    match seen.domains.iter().find(|d| d.hostname == hostname) {
        Some(SeenDomain {
            service: Some(s), ..
        }) if s == worker => Step::Ok {
            what: "custom domain".into(),
            name: hostname.to_string(),
        },
        Some(SeenDomain {
            service: Some(s), ..
        }) => Step::Conflict {
            what: "custom domain".into(),
            name: hostname.to_string(),
            why: format!("it is already served by Worker {s}"),
        },
        Some(SeenDomain {
            zone_id: Some(z), ..
        }) => Step::AttachDomain {
            hostname: hostname.to_string(),
            zone_id: z.clone(),
            worker: worker.into(),
        },
        _ => Step::Blocked {
            why: format!("the zone of {hostname} is not in the instance's account"),
        },
    }
}

/// Why the home instance's redirects are never served: they need the instance's own Worker to
/// carry the redirect map, and the home instance's plan uploads no Worker.
pub const HOME_REDIRECTS: &str = "redirects are answered by the instance's own Worker, and the \
                                  home instance's plan uploads none: the platform deploys its \
                                  Workers";

/// The custom domain steps of the instance's redirect hosts, each like a Domain target's. The
/// home instance's are blocked ([`HOME_REDIRECTS`]).
fn redirect_domains(
    instance: &Instance,
    worker: &str,
    seen: &Observed,
    owned: Option<&PlatformOwned>,
) -> Vec<Step> {
    if instance.redirects.is_empty() {
        return Vec::new();
    }
    if owned.is_some() {
        return vec![Step::Blocked {
            why: HOME_REDIRECTS.into(),
        }];
    }
    instance
        .redirects
        .iter()
        .map(|r| domain_step(seen, &r.host.to_ascii_lowercase(), worker))
        .collect()
}

/// The digest of what is uploaded as the Worker once its redirects are added: `site` (the site
/// module's digest, `None` with no site) as it is when there are none, so instances without
/// redirects keep their digests and read back unchanged.
pub fn with_redirects(site: Option<&str>, redirects: Option<&str>) -> String {
    match (site, redirects) {
        (Some(site), None) => site.to_string(),
        (site, redirects) => pigeon_core::oauth::hash(
            &json!({
                "site": site,
                "redirect_module": super::redirects::MODULE,
                "compatibility_date": COMPATIBILITY_DATE,
                "binding": super::redirects::BINDING,
                "redirects": redirects,
            })
            .to_string(),
        ),
    }
}

/// The plan of an instance with redirects and no site: its Worker, answering only its
/// redirects (no bucket, no preview), and each redirect host as a custom domain of it.
fn with_mounts(module: String, mounts: &[super::site_mount::Mount]) -> String {
    if mounts.is_empty() {
        return module;
    }
    pigeon_core::oauth::hash(
        &json!({
            "module": module,
            "mount_module": super::site_mount::wrap(SITE_WORKER),
            "mounts": mounts,
        })
        .to_string(),
    )
}

#[allow(clippy::too_many_arguments)]
fn redirect_only(
    instance: &Instance,
    worker: &str,
    map: String,
    seen: &Observed,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    data: Option<&InlineData>,
    mounts: &[super::site_mount::Mount],
) -> Vec<Step> {
    if owned.is_some() {
        return vec![Step::Blocked {
            why: HOME_REDIRECTS.into(),
        }];
    }
    let module = with_redirects(None, Some(&map));
    let module = with_services(&module, &services(instance));
    let module = with_mounts(with_inline(&module, data), mounts);
    let uploaded = ledger
        .workers
        .iter()
        .find(|(n, _)| n == worker)
        .map(|(_, d)| d.as_str());
    let reach = data.and_then(|d| d.reach.clone());
    let upload = |replaces: bool, reason: Option<String>| Step::UploadWorker {
        name: worker.into(),
        bucket: None,
        jurisdiction: None,
        module: module.clone(),
        replaces,
        origin: None,
        redirects: Some(map.clone()),
        data: data.cloned(),
        mounts: mounts.to_vec(),
        reason,
    };
    let mut steps = vec![match (seen.worker_exists, uploaded) {
        (false, _) => upload(false, None),
        (true, Some(d)) if d == module && reach.is_none() => Step::Ok {
            what: "worker".into(),
            name: worker.into(),
        },
        (true, Some(_)) => upload(true, reach),
        (true, None) => Step::Conflict {
            what: "worker".into(),
            name: worker.into(),
            why: "a Worker with this name exists, and pigeon did not upload it".into(),
        },
    }];
    if data.is_some() {
        steps.push(workers_dev(seen, worker));
    }
    steps.extend(redirect_domains(instance, worker, seen, owned));
    steps
}

/// The workers.dev step of `worker`: on, to be turned on, or blocked on the account's
/// subdomain.
fn workers_dev(seen: &Observed, worker: &str) -> Step {
    match (&seen.account_subdomain, seen.workers_dev) {
        (None, _) => Step::Blocked {
            why: "the account has no workers.dev subdomain yet: the person picks one in the \
                  dashboard (Workers & Pages, then the subdomain), once"
                .into(),
        },
        (Some(_), Some(true)) => Step::Ok {
            what: "workers.dev".into(),
            name: worker.into(),
        },
        (Some(_), _) => Step::EnableWorkersDev {
            name: worker.into(),
        },
    }
}

/// What the plan says about redirects beside its steps: that removing one detaches nothing.
pub const REDIRECTS_NOTE: &str = "Removing a redirect detaches nothing: pigeon never deletes, so \
                                  its host stays a custom domain of the instance's Worker (which \
                                  then serves the site there, or answers 404 with no site) until \
                                  a person detaches it or the instance is retired.";

/// What a linked account holds for the catalogue capabilities its record enables
/// (docs/plans/capability-scoping.md, M4), read only for those it enables, so a record that
/// enables none is observed, planned and digested as before.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct SeenCapabilities {
    /// Whether the account has a Secrets Store: `None` when the record does not enable
    /// `secrets`, or the link may not read it (see `refused`).
    pub secrets_store: Option<bool>,
    /// For each capability the link cannot serve, why: such as "re-link to enable secrets".
    pub refused: Vec<(String, String)>,
    /// The capability Workers (M5) that exist in the account, of those the record places
    /// `own_worker` ([`own_workers`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<String>,
}

/// The steps the record's catalogue capabilities need in its linked account, after the site's:
/// a capability the link cannot serve is left alone with why (a person re-links first), so the
/// site's steps still apply; `secrets` needs a Secrets Store, made when the account has none. A
/// home record needs none here: the platform runs them.
pub fn capability_steps(instance: &Instance, seen: &SeenCapabilities) -> Vec<Step> {
    if instance.account == AccountRef::Home {
        return Vec::new();
    }
    let mut steps: Vec<Step> = seen
        .refused
        .iter()
        .map(|(name, why)| Step::Keep {
            what: "capability".into(),
            name: name.clone(),
            why: why.clone(),
        })
        .collect();
    match seen.secrets_store {
        Some(true) => steps.push(Step::Ok {
            what: "secrets store".into(),
            name: "the account's".into(),
        }),
        Some(false) => steps.push(Step::CreateSecretsStore {
            name: crate::secrets::LINKED_STORE.into(),
        }),
        None => {}
    }
    steps
}

/// A capability's own-Worker build for a linked account (capability scoping, M5): its one JS
/// module and the Service Binding name the instance Worker reaches it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkedWorker {
    pub capability: &'static str,
    pub binding: &'static str,
    pub module: &'static str,
}

/// The capabilities with an own-Worker build for a linked account: none yet. `models` and
/// `ai-agents` offer `own_worker`, but neither has a build fit for a linked account (M4 steps 5
/// and 6), so `catalogue::linked_placements` offers `inline` alone for every entry until one is
/// listed here.
pub const LINKED_WORKERS: &[LinkedWorker] = &[];

/// The digest of what is uploaded as capability Worker `w`: its module and compatibility date.
pub fn capability_worker_digest(w: &LinkedWorker) -> String {
    pigeon_core::oauth::hash(
        &json!({
            "capability": w.capability,
            "module": w.module,
            "compatibility_date": COMPATIBILITY_DATE,
        })
        .to_string(),
    )
}

/// The record's capabilities placed `own_worker` that have a build in `builds`, as the instance
/// Worker's Service Bindings: `(binding, worker)`, in the record's order.
pub fn services_with(instance: &Instance, builds: &[LinkedWorker]) -> Vec<(String, String)> {
    if instance.account == AccountRef::Home {
        return Vec::new();
    }
    instance
        .capabilities
        .iter()
        .filter(|(_, s)| s.placement == Some(crate::catalogue::Placement::OwnWorker))
        .filter(|(name, _)| !crate::data_store::planned_apart(name))
        .filter_map(|(name, _)| {
            let w = builds.iter().find(|w| w.capability == name)?;
            Some((
                w.binding.to_string(),
                crate::catalogue::own_worker_name(&instance.id, name),
            ))
        })
        .collect()
}

/// [`services_with`] the builds there are ([`LINKED_WORKERS`]).
pub fn services(instance: &Instance) -> Vec<(String, String)> {
    services_with(instance, LINKED_WORKERS)
}

/// The instance Worker's digest once its Service Bindings are added: `module` as it is when
/// there are none, so every instance without an own-Worker capability keeps its digest.
pub fn with_services(module: &str, services: &[(String, String)]) -> String {
    if services.is_empty() {
        return module.to_string();
    }
    pigeon_core::oauth::hash(&json!({ "module": module, "services": services }).to_string())
}

/// The steps for the record's capabilities placed `own_worker` in its linked account, before
/// the instance Worker's (which binds them): each Worker uploaded when missing or changed,
/// unchanged when pigeon's last upload matches, a conflict when a Worker of that name is not
/// pigeon's, and blocked when there is no build for it (`builds`). `seen` names the own Workers
/// that exist. Nothing for home, or for a record with none.
pub fn capability_workers_with(
    instance: &Instance,
    seen: &SeenCapabilities,
    ledger: &Ledger,
    builds: &[LinkedWorker],
) -> Vec<Step> {
    if instance.account == AccountRef::Home {
        return Vec::new();
    }
    let mut steps = Vec::new();
    for (cap, settings) in &instance.capabilities {
        if settings.placement != Some(crate::catalogue::Placement::OwnWorker)
            || crate::data_store::planned_apart(cap)
        {
            continue;
        }
        let name = crate::catalogue::own_worker_name(&instance.id, cap);
        let Some(build) = builds.iter().find(|w| w.capability == cap) else {
            steps.push(Step::Blocked {
                why: format!("{cap} has no Worker build for a linked account yet"),
            });
            continue;
        };
        let module = capability_worker_digest(build);
        let uploaded = ledger
            .workers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, d)| d.as_str());
        let upload = |replaces: bool| Step::UploadCapabilityWorker {
            capability: cap.clone(),
            name: name.clone(),
            binding: build.binding.to_string(),
            module: module.clone(),
            replaces,
        };
        steps.push(match (seen.workers.contains(&name), uploaded) {
            (false, _) => upload(false),
            (true, Some(d)) if d == module => Step::Ok {
                what: "worker".into(),
                name,
            },
            (true, Some(_)) => upload(true),
            (true, None) => Step::Conflict {
                what: "worker".into(),
                name,
                why: "a Worker with this name exists, and pigeon did not upload it".into(),
            },
        });
    }
    steps
}

/// [`capability_workers_with`] the builds there are ([`LINKED_WORKERS`]).
pub fn capability_workers(
    instance: &Instance,
    seen: &SeenCapabilities,
    ledger: &Ledger,
) -> Vec<Step> {
    capability_workers_with(instance, seen, ledger, LINKED_WORKERS)
}

/// The names of the own Workers `instance`'s record places in its linked account, which
/// [`SeenCapabilities::workers`] says exist or not.
pub fn own_workers(instance: &Instance) -> Vec<String> {
    instance
        .capabilities
        .iter()
        .filter(|(_, s)| s.placement == Some(crate::catalogue::Placement::OwnWorker))
        .filter(|(name, _)| !crate::data_store::planned_apart(name))
        .map(|(name, _)| crate::catalogue::own_worker_name(&instance.id, name))
        .collect()
}

/// The digest an approval binds: the instance, its version, the account and the steps.
pub fn digest(instance: &Instance, account_id: &str, steps: &[Step]) -> String {
    pigeon_core::oauth::hash(
        &json!({
            "instance": instance.id,
            "version": instance.version,
            "account_id": account_id,
            "steps": steps.iter().filter(|s| !matches!(s, Step::DataCapacity { .. })).collect::<Vec<_>>(),
        })
        .to_string(),
    )
}

/// Binds the ordered operations and the reported observations. Provider enumeration
/// order for unchanged resources is immaterial. Capacity measurements are advisory.
pub fn stable_digest(instance: &Instance, account_id: &str, steps: &[Step]) -> String {
    let mut unchanged = Vec::new();
    let mut ordered = Vec::new();
    for step in steps {
        match step {
            Step::Ok { what, name } => unchanged.push((what, name)),
            Step::DataCapacity { .. } => {}
            _ => ordered.push(step),
        }
    }
    unchanged.sort_unstable();
    pigeon_core::oauth::hash(
        &json!({
            "fingerprint_version": 2,
            "instance": instance.id,
            "version": instance.version,
            "account_id": account_id,
            "ordered_steps": ordered,
            "unchanged": unchanged,
        })
        .to_string(),
    )
}

/// The ledger after `step` was applied.
pub fn record(ledger: &mut Ledger, step: &Step) {
    match step {
        Step::EmptyDataBucket { report, .. } => ledger.dehydrating = Some(report.clone()),
        Step::DeleteDataBucket { bucket } => {
            ledger.buckets.retain(|b| b != bucket);
            ledger.protected_buckets.retain(|b| b != bucket);
        }
        Step::MarkDehydrated { .. } => ledger.dehydrating = None,
        Step::CreateBucket {
            name, protected, ..
        } => {
            if !ledger.buckets.contains(name) {
                ledger.buckets.push(name.clone());
            }
            if *protected && !ledger.protected_buckets.contains(name) {
                ledger.protected_buckets.push(name.clone());
            }
        }
        Step::CreateJobsAuditBucket { name } if !ledger.jobs_audit_buckets.contains(name) => {
            ledger.jobs_audit_buckets.push(name.clone());
        }
        Step::UploadCapabilityWorker { name, module, .. } => {
            ledger.workers.retain(|(n, _)| n != name);
            ledger.workers.push((name.clone(), module.clone()));
        }
        Step::UploadWorker {
            name,
            module,
            origin,
            ..
        } => {
            if origin.is_some() && !ledger.protected_workers.contains(name) {
                ledger.protected_workers.push(name.clone());
            }
            ledger.workers.retain(|(n, _)| n != name);
            ledger.workers.push((name.clone(), module.clone()));
        }
        Step::AttachDomain { hostname, .. } | Step::AdoptDomain { hostname, .. }
            if !ledger.domains.contains(hostname) =>
        {
            ledger.domains.push(hostname.clone());
        }
        Step::ReleaseDomain { hostname, .. } => ledger.domains.retain(|d| d != hostname),
        Step::ReleaseMailZone { zone, zone_id } => {
            ledger.email_zones.retain(|z| z != zone);
            ledger.email_rules.retain(|(z, _)| z != zone_id);
            ledger.tenant_catch_alls.retain(|z| z != zone_id);
        }
        Step::AttachSubdomain { hostname, .. } if !ledger.subdomains.contains(hostname) => {
            ledger.subdomains.push(hostname.clone());
        }
        Step::CreateSecretsStore { name } if !ledger.secrets_stores.contains(name) => {
            ledger.secrets_stores.push(name.clone());
        }
        Step::CreateDatabase { name } if !ledger.databases.contains(name) => {
            ledger.databases.push(name.clone());
        }
        Step::UploadDataWorker { name, module, .. } => {
            ledger.workers.retain(|(n, _)| n != name);
            ledger.workers.push((name.clone(), module.clone()));
        }
        Step::CreateQueue { name, .. } if !ledger.queues.contains(name) => {
            ledger.queues.push(name.clone());
        }
        Step::QueueBackupInventory {
            generation, rescan, ..
        } => {
            ledger.backup_inventory = Some(generation.clone());
            if let Some(rescan) = rescan {
                ledger.backup_rescans = *rescan;
            }
        }
        Step::EnableEmailRouting { zone, .. } | Step::SetCatchAll { zone, .. }
            if !ledger.email_zones.contains(zone) =>
        {
            ledger.email_zones.push(zone.clone());
        }
        _ => {}
    }
}

/// The plan as the approval shows it: each step's line with its kind (`Step::kind`), in plan
/// order, and how many are already in place. The dialog lists the stops, changes and notices
/// and folds the unchanged steps into their count; the digest still covers every step.
pub fn shown(steps: &[Step]) -> (Vec<Value>, usize) {
    let shown = steps
        .iter()
        .zip(describe(steps))
        .map(|(step, text)| json!({ "kind": step.kind(), "text": text }))
        .collect();
    let unchanged = steps.iter().filter(|s| s.kind() == "unchanged").count();
    (shown, unchanged)
}

/// The plan as the person reads it: one line per step.
pub fn describe(steps: &[Step]) -> Vec<Value> {
    steps
        .iter()
        .map(|s| match s {
            Step::Ok { what, name } => json!(format!("{what} {name}: already there, unchanged")),
            Step::CreateJobsAuditBucket { name } => json!(format!("create private Jobs audit bucket {name}")),
            Step::CreateBucket {
                name,
                jurisdiction,
                protected,
            } => json!(format!(
                "create {}R2 bucket {name}{}",
                if *protected { "private " } else { "" },
                jurisdiction
                    .as_deref()
                    .map(|j| format!(" (jurisdiction {j})"))
                    .unwrap_or_default()
            )),
            Step::UploadWorker {
                name,
                bucket,
                replaces,
                origin,
                redirects,
                data,
                mounts,
                reason,
                ..
            } => {
                let because = reason.as_deref().map(|r| format!(". {r}")).unwrap_or_default();
                let inline = data
                    .as_ref()
                    .map(|d| {
                        format!(
                            "; it also runs the data store inline: build {}, reading bucket {} \
                             as DATA and D1 {} as DB, with a new DATA_KEY that core keeps \
                             sealed; its workers.dev address answers only calls signed with \
                             that key at /data/call, and its email and queue handlers are the \
                             data Worker's{}{}",
                            d.artifact, d.bucket, d.database,
                            if d.mail_import { ", with the signed historical mail importer enabled" } else { "" },
                            d.mail_import_audit.as_ref()
                                .map(|bucket| format!(", writing its audits to {bucket}"))
                                .unwrap_or_default()
                        )
                    })
                    .unwrap_or_default()
                    + &because;
                let verb = if *replaces { "update" } else { "upload" };
                let hosts = redirects
                    .as_deref()
                    .and_then(|m| serde_json::from_str::<serde_json::Map<String, Value>>(m).ok())
                    .map(|m| m.keys().cloned().collect::<Vec<_>>().join(", "))
                    .filter(|h| !h.is_empty());
                let first = hosts
                    .as_deref()
                    .map(|h| format!("; it answers {h} with its redirect first"))
                    .unwrap_or_default();
                if !mounts.is_empty() {
                    let paths = mounts.iter().map(|mount| format!("https://{}/{}/", mount.hostname, mount.segment))
                        .collect::<Vec<_>>().join(", ");
                    return json!(format!("{verb} Worker {name} with private site buckets for {paths}{inline}"));
                }
                match bucket {
                    Some(bucket) => json!(format!(
                        "{verb} {}Worker {name}, reading bucket {bucket} as {SITE_BINDING}; it \
                         serves the live deploy, or \"nothing deployed yet\" until the first{first}{inline}",
                        if origin.is_some() {
                            "authenticated origin "
                        } else {
                            ""
                        }
                    )),
                    None => json!(format!(
                        "{verb} Worker {name}, with no site: it answers only its redirects ({}) \
                         and 404 for anything else{inline}",
                        hosts.as_deref().unwrap_or("none")
                    )),
                }
            }
            Step::RegisterSiteMount { mount } => json!(format!(
                "register https://{}/{}/ as site {}",
                mount.hostname, mount.segment, mount.site,
            )),
            Step::EnableWorkersDev { name } => {
                json!(format!("turn on {name}'s workers.dev address"))
            }
            Step::UploadCapabilityWorker {
                capability,
                name,
                binding,
                replaces,
                ..
            } => json!(format!(
                "{} {capability}'s own Worker {name}; the instance's Worker reaches it as \
                 {binding}, and retire removes it",
                if *replaces { "update" } else { "upload" }
            )),
            Step::CreateSecretsStore { name } => json!(format!(
                "create the account's Secrets Store, {name}, for the secrets capability; its \
                 secrets are listed on Access › Secrets, and retire leaves it"
            )),
            Step::AttachDomain {
                hostname, worker, ..
            } => json!(format!(
                "serve {hostname} from Worker {worker} as a Workers Custom Domain; Cloudflare \
                 creates its DNS record and certificate"
            )),
            Step::AdoptDomain { hostname, worker, .. } => json!(format!(
                "record {hostname}, already served by Worker {worker}, as pigeon's custom domain; \
                 nothing in the account changes"
            )),
            Step::ReleaseDomain {
                hostname,
                attachment: Some(Release { worker, .. }),
            } => json!(format!(
                "stop serving {hostname} from Worker {worker}: delete its custom domain, so \
                 Cloudflare removes its DNS record and certificate, and forget it"
            )),
            Step::ReleaseDomain {
                hostname,
                attachment: None,
            } => json!(format!(
                "forget {hostname}: none of the instance's Workers serves it any more"
            )),
            Step::ReleaseMailZone { zone, .. } => json!(format!(
                "stop holding {zone}'s mail: its Email Routing and catch-all are left as they \
                 are for whoever takes the zone; nothing in the account changes"
            )),
            Step::AttachSubdomain {
                hostname,
                worker,
                upstream,
                ..
            } => json!(format!(
                "serve {hostname} from Worker {worker} as a Workers Custom Domain in the \
                 platform's account (Cloudflare creates its DNS record and certificate); it \
                 passes requests through to {upstream}"
            )),
            Step::Conflict { what, name, why } => {
                json!(format!(
                    "stop: {what} {name}: {why}; pigeon leaves it alone"
                ))
            }
            Step::Blocked { why } => json!(format!("stop: {why}")),
            Step::Keep { what, name, why } => {
                json!(format!("{what} {name}: {why}; pigeon leaves it alone"))
            }
            Step::CreateDatabase { name } => json!(format!(
                "create D1 database {name} for the data store's record; a plan never deletes it"
            )),
            Step::Migrate {
                database,
                migrations,
            } => json!(format!(
                "apply migrations {} to D1 database {database}",
                migrations.join(", ")
            )),
            Step::DropLegacyCatalog { database, tables, .. } if tables.is_empty() => {
                json!(format!("release an interrupted archive maintenance trigger from D1 {database}"))
            }
            Step::DropLegacyCatalog { database, tables, .. } => json!(format!(
                "start background cleanup to drop {} derived tables from D1 {database}, rebuildable from retained manifests: {}",
                tables.len(), tables.join(", ")
            )),
            Step::DataCapacity { database, bytes, used_bytes, warn } => {
                let measure = used_bytes.map_or_else(
                    || format!("{bytes} allocated bytes; used bytes unavailable"),
                    |used| format!("{used} used bytes and {bytes} allocated bytes"),
                );
                let watermark = if *warn {
                    "; at or above the 9 GB capacity watermark"
                } else {
                    ""
                };
                let limit = if *bytes >= pigeon_ingest::datastore::DATABASE_LIMIT_BYTES {
                    "; allocated size is at or above the 10 GB D1 limit"
                } else if *bytes >= pigeon_ingest::datastore::DATABASE_WATERMARK_BYTES {
                    "; allocated size is near the 10 GB D1 limit"
                } else {
                    ""
                };
                json!(format!("D1 {database}: {measure}{watermark}{limit}"))
            }
            Step::UploadDataWorker {
                name,
                artifact,
                bucket,
                database,
                catalog,
                backup,
                ingest_runtime,
                mail_import,
                mail_import_audit,
                publisher,
                backup_rescan,
                dehydrate,
                export,
                replaces,
                reason,
                ..
            } => json!(format!(
                "{} data Worker {name} from build {artifact}, {} and                  D1 {database} as DB{}{}{}{}{}{}, with a new DATA_KEY that core keeps sealed; then turn on                  its workers.dev address for signed Data requests{}{}",
                if *replaces { "update" } else { "upload" },
                if *dehydrate == Some(pigeon_ingest::dehydrate::Binding::Dehydrated) {
                    "binding no R2 bucket (DATA)".to_string()
                } else {
                    format!("reading bucket {bucket} as DATA")
                },
                catalog.as_deref().map(|d| format!(" and D1 {d} as CATALOG")).unwrap_or_default(),
                backup
                    .as_deref()
                    .map(|b| match backup_rescan {
                        Some(n) => format!(
                            ", copying new objects to B2 bucket {b} and binding backup rescan \
                             {n}'s inventory generation before its kickoff is queued"
                        ),
                        None => format!(", copying new objects to B2 bucket {b}"),
                    })
                    .unwrap_or_default(),
                if *mail_import { ", authorizing the historical mail importer" } else { "" },
                mail_import_audit.as_ref()
                    .map(|bucket| format!(", writing its audits to {bucket}"))
                    .unwrap_or_default(),
                ingest_runtime
                    .as_ref()
                    .map(|runtime| format!(", attaching the ingest container pinned to {}", runtime.image))
                    .unwrap_or_default(),
                publisher.as_ref()
                    .map(|p| format!(", binding Secrets Store slot {} for multipart publishing to {}", p.slot, p.bucket))
                    .unwrap_or_default(),
                match dehydrate {
                    Some(pigeon_ingest::dehydrate::Binding::Frozen) => ", frozen for dehydration: \
                        it refuses every write and answers mail with a temporary failure (4xx) so \
                        senders retry; reads keep working",
                    Some(pigeon_ingest::dehydrate::Binding::Dehydrated) => ", dehydrated: reads \
                        that need the bucket answer \"dehydrated: restore from B2\"",
                    None => "",
                }
                .to_string()
                    + &export
                        .as_ref()
                        .map(|e| match e.mode {
                            pigeon_ingest::export::Mode::DryRun => format!(
                                ", binding a dry run of the Data export to B2 bucket {} \
                                 (generation {}, its key in its own slot): it names every file \
                                 and reports, and copies nothing",
                                e.bucket, e.generation
                            ),
                            pigeon_ingest::export::Mode::Run => format!(
                                ", binding the Data export to B2 bucket {} (generation {}, its \
                                 key in its own slot): once started (data_export_start) it \
                                 copies every stored file there once, as real files by type, \
                                 with an index",
                                e.bucket, e.generation
                            ),
                        })
                        .unwrap_or_default(),
                reason.as_deref().map(|r| format!(". {r}")).unwrap_or_default(),
            )),
            Step::WriteEmailConfig { database, digest } => json!(format!(
                "write the email handler's configuration (mailboxes and forwarding from the                  record, digest {}) into D1 {database}",
                &digest[..digest.len().min(12)]
            )),
            Step::CreateQueue {
                name,
                consumer,
                dead_letter,
            } => json!(format!(
                "create queue {name}{}{}",
                consumer
                    .as_deref()
                    .map(|c| format!(", consumed by {c}"))
                    .unwrap_or_default(),
                dead_letter
                    .as_deref()
                    .map(|d| format!(", failures to {d}"))
                    .unwrap_or_default()
            )),
            Step::ConfigureBackupConsumer { queue, worker, dead_letter } => json!(format!(
                "have {worker} consume backup queue {queue}, with failures sent to {dead_letter}"
            )),
            Step::QueueBackupInventory {
                queue,
                rescan: Some(rescan),
                ..
            } => json!(format!(
                "rescan {rescan} of the B2 backup: re-list every Data object in bounded pages \
                 and enqueue each on {queue}; only what B2 does not already hold is copied, \
                 since a backup object's name identifies its bytes (replays are safe)"
            )),
            Step::QueueBackupInventory { queue, .. } => json!(format!(
                "scan existing Data objects in bounded pages and enqueue their B2 backups on {queue}"
            )),
            Step::StartBrowseBackfill => json!(
                "Start or resume bounded catalog replay of retained ingest manifests into this instance's D1."
            ),
            Step::AddBucketNotification { bucket, queue } => json!(format!(
                "send bucket {bucket}'s new objects to queue {queue}, for the B2 backup (deletes                  are not mirrored)"
            )),
            Step::SetMultipartLifecycle { bucket } => json!(format!(
                "keep an R2 lifecycle rule on {bucket}: abort incomplete multipart uploads \
                 after 7 days (its other rules are kept)"
            )),
            Step::RemovePublisherSlot { slot, .. } => json!(format!(
                "remove the earlier multipart publisher credential {slot} from the Secrets Store"
            )),
            Step::MintPublisherToken { bucket, .. } => json!(format!(
                "mint a bucket-scoped R2 token for {bucket} (object read and write on that \
                 bucket only, expiring in a year) with the link's Account API Tokens Write, \
                 and store its credential in the Secrets Store for the Data Worker; the next \
                 plan binds it"
            )),
            Step::RevokePublisherToken { token, bucket } => json!(format!(
                "revoke the earlier minted R2 token {token} for {bucket}"
            )),
            Step::Pending { what, why } => json!(format!("pending: {what}: {why}")),
            Step::EmptyDataBucket {
                bucket,
                objects,
                report,
                verified_ms,
                manifest,
                retain_until_ms,
                backup,
                databases,
                resumes,
                ..
            } => json!(format!(
                "{} R2 bucket {bucket} ({objects} object{}{}): the B2 backup holds every \
                 object, verified at {}, manifest digest {manifest} (in B2 bucket {backup}, \
                 report {report}); the shortest retain-until is {}; the D1 database{} {} \
                 {} not in B2 and {} kept",
                if *resumes { "finish deleting every object of" } else { "delete every object of" },
                if *objects == 1 { "" } else { "s" },
                if *resumes { " left" } else { "" },
                pigeon_ingest::dehydrate::ms_iso(*verified_ms),
                retain_until_ms.map_or("unknown (no object)".to_string(), pigeon_ingest::dehydrate::ms_iso),
                if databases.len() == 1 { "" } else { "s" },
                databases.join(" and "),
                if databases.len() == 1 { "is" } else { "are" },
                if databases.len() == 1 { "is" } else { "are" },
            )),
            Step::DeleteDataBucket { bucket } => json!(format!(
                "delete the emptied R2 bucket {bucket}"
            )),
            Step::MarkDehydrated { manifest, .. } => json!(format!(
                "record the store as dehydrated, with manifest {} (digest {}) in B2 bucket {}",
                manifest.index, manifest.digest, manifest.bucket
            )),
            Step::RemoveStaleDns {
                name,
                kind,
                content,
                why,
                ..
            } => json!(format!(
                "stale, to replace: delete {kind} {name} \"{}\" ({why})",
                content.trim().trim_matches('"')
            )),
            Step::EnableEmailRouting { zone, adds, .. } if !adds.is_empty() => json!(format!(
                "turn on Email Routing for {zone}: Cloudflare then writes these DNS records: {}",
                adds.join("; ")
            )),
            Step::EnableEmailRouting { zone, .. } => json!(format!(
                "turn on Email Routing for {zone}: Cloudflare adds its MX records                  (route1-3.mx.cloudflare.net), its SPF and its DKIM"
            )),
            Step::SetCatchAll { zone, worker, .. } => json!(format!(
                "send every address @{zone} (the catch-all rule) to Worker {worker}"
            )),
            Step::CreateEmailRule {
                zone,
                address,
                worker,
                ..
            } => json!(format!(
                "create the literal rule for {address} in {zone} to send to Worker {worker}"
            )),
            Step::AddDestination { email } => json!(format!(
                "add forward destination {email}; Cloudflare emails it a link, and forwarding                  to it waits until it is verified"
            )),
        })
        .collect()
}
