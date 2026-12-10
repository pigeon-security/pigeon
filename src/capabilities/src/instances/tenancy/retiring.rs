//! Retiring a Shared Sites tenant (docs/plans/shared-sites-accounts.md, "Retiring a tenant"):
//! removing what the tenant owns in the shared account, by receipt, and nothing a sibling or
//! the incumbent holds. Pure: the capability observes ([`Seen`]), this decides ([`plan`]), and
//! the capability applies each step in the order [`plan`] gives, recording each in a
//! [`Journal`] so a run that stopped part way resumes where it stopped.
//!
//! The inventory is the tenancy group's claims owned by the tenant and the tenant's own ledger
//! (`ledger:{id}`, pigeon's provisioning receipts), never a name pattern. A provider resource
//! is removed only when the group says the tenant owns its name and a receipt says pigeon made
//! it; every step names that proof. The account, its Secrets Store, every zone and anything
//! without a receipt are kept and listed.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Group, Kind, Resource, SHARED, covers};
use crate::instances::plan::Ledger;
use crate::instances::record::{AccountRef, Instance};
use crate::instances::retire::{SeenBucket, SeenWorker, SiteUser, state_keys};

/// The Directory op that drops a retired tenant's entries from the account inventory.
pub const OP: &str = "cf.tenancy.retire";

/// A provider resource the plan looked at by its exact name: listed when it exists, with the
/// provider's id for it when it has one (a D1 database, a queue, a Container application, a
/// Secrets Store secret).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SeenNamed {
    pub name: String,
    pub id: Option<String>,
}

/// A hostname's custom-domain attachment as the account has it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SeenAttachment {
    pub hostname: String,
    /// The Worker it serves, when it is attached.
    pub service: Option<String>,
    /// Cloudflare's attachment id.
    pub provider_id: Option<String>,
}

/// Another instance's link to the same account, and who linked it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SiblingLink {
    pub instance: String,
    pub linked_by_id: Option<String>,
}

/// What is there now, for [`plan`].
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Whether the provider was read through the tenant's own link. False when nothing needed
    /// reading (no claim or receipt names a provider resource) or there is no link to read with.
    pub provider_read: bool,
    /// Whether the tenant has an account link kept, and who linked it.
    pub linked: bool,
    pub linked_by_id: Option<String>,
    /// The other links to the same account.
    pub sibling_links: Vec<SiblingLink>,
    pub workers: Vec<SeenWorker>,
    pub buckets: Vec<SeenBucket>,
    pub databases: Vec<SeenNamed>,
    pub queues: Vec<SeenNamed>,
    pub apps: Vec<SeenNamed>,
    pub domains: Vec<SeenAttachment>,
    /// The Secrets Store secrets a tenant claim names or covers.
    pub secrets: Vec<SeenNamed>,
    pub site_users: Vec<SiteUser>,
    /// Work for the tenant that has not finished: ingest runs, publishing jobs, mail imports,
    /// migrations. Each stops the plan.
    pub unfinished: Vec<String>,
}

/// One step of a tenant retire plan, in the order it runs. Each provider step carries the
/// proof that the tenant owns what it removes: its claim in the account inventory and
/// pigeon's receipt for it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    /// There, but not the tenant's to remove: left alone.
    Keep {
        what: String,
        name: String,
        why: String,
    },
    /// Something that stops the plan.
    Blocked { why: String },
    /// Detach a custom domain from the tenant's Worker.
    DetachDomain {
        hostname: String,
        worker: String,
        proof: String,
    },
    /// Turn off the Worker's workers.dev address.
    DisableWorkersDev { name: String, proof: String },
    /// Delete the tenant's Worker.
    DeleteWorker { name: String, proof: String },
    /// Delete the tenant's queue.
    DeleteQueue {
        name: String,
        id: String,
        proof: String,
    },
    /// Delete the tenant's Container application.
    DeleteContainerApp {
        name: String,
        id: String,
        proof: String,
    },
    /// Delete every object in the tenant's bucket; for its Data store's, with why (`data`).
    EmptyBucket {
        name: String,
        jurisdiction: Option<String>,
        objects: u64,
        /// More than `objects`, as the dedicated step's `more`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
        proof: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<crate::instances::retire::DataCopy>,
    },
    /// Delete the tenant's (now empty) bucket.
    DeleteBucket {
        name: String,
        jurisdiction: Option<String>,
        proof: String,
    },
    /// Delete the tenant's D1 database.
    DeleteDatabase {
        name: String,
        id: String,
        proof: String,
    },
    /// Delete a Secrets Store secret pigeon wrote for the tenant.
    DeleteSecret {
        store: String,
        name: String,
        id: String,
        proof: String,
    },
    /// Revoke an account API token the tenant's apply minted.
    RevokeToken { id: String, proof: String },
    /// Drop the tenant's admission, claims (reservations and receipts) and zone ownership from
    /// the account inventory, through its revision check.
    ReleaseTenancy {
        account: String,
        revision: u64,
        admitted: bool,
        claims: Vec<Resource>,
        zones: Vec<String>,
    },
    /// Remove a Directory site user of the tenant's host, with its passkeys and sessions.
    RemoveSiteUser { id: String, host: String },
    /// Forget pigeon's per-instance Directory keys for the tenant.
    ForgetKeys { keys: Vec<String> },
    /// Forget the tenant's link and revoke its own grant. Sibling links are not touched.
    RevokeLink,
    /// Forget the tenant's link, keeping its grant: a sibling's link in the same account was
    /// made by the same person (or by someone unrecorded), so the grant may be theirs too.
    ForgetLink { shared_with: Vec<String> },
    /// Remove the tenant's record and its place in the index: always last.
    RemoveRecord { id: String },
}

impl Step {
    /// Whether running it removes something.
    pub fn removes(&self) -> bool {
        !matches!(self, Step::Keep { .. } | Step::Blocked { .. })
    }

    /// Whether it stops the plan from being applied.
    pub fn stops(&self) -> bool {
        matches!(self, Step::Blocked { .. })
    }

    /// Whether it acts on the shared account through the tenant's own link.
    pub fn in_linked_account(&self) -> bool {
        matches!(
            self,
            Step::DetachDomain { .. }
                | Step::DisableWorkersDev { .. }
                | Step::DeleteWorker { .. }
                | Step::DeleteQueue { .. }
                | Step::DeleteContainerApp { .. }
                | Step::EmptyBucket { .. }
                | Step::DeleteBucket { .. }
                | Step::DeleteDatabase { .. }
                | Step::DeleteSecret { .. }
                | Step::RevokeToken { .. }
        )
    }

    /// Its place in the order: stop serving, Workers, queues and Container applications,
    /// buckets (emptied first), D1, secrets and tokens; then pigeon's state, the record last.
    /// Kept and blocked lines sort first.
    pub fn phase(&self) -> u8 {
        match self {
            Step::Keep { .. } | Step::Blocked { .. } => 0,
            Step::DetachDomain { .. } => 1,
            Step::DisableWorkersDev { .. } => 2,
            Step::DeleteWorker { .. } => 3,
            Step::DeleteQueue { .. } | Step::DeleteContainerApp { .. } => 4,
            Step::EmptyBucket { .. } => 5,
            Step::DeleteBucket { .. } => 6,
            Step::DeleteDatabase { .. } => 7,
            Step::DeleteSecret { .. } | Step::RevokeToken { .. } => 8,
            Step::ReleaseTenancy { .. } => 9,
            Step::RemoveSiteUser { .. } => 10,
            Step::ForgetKeys { .. } => 11,
            Step::RevokeLink | Step::ForgetLink { .. } => 12,
            Step::RemoveRecord { .. } => 13,
        }
    }
}

/// Why the instance may not be retired as a tenant, if it may not: the home instance, and an
/// instance in a shared account that is not a tenant (the converted incumbent or a resident).
pub fn refusal(instance: &Instance, group: Option<&Group>) -> Option<String> {
    if instance.account == AccountRef::Home {
        return crate::instances::retire::refusal(instance);
    }
    if !instance.shared_sites && group.is_some() {
        return Some(format!(
            "{} keeps its resources in a shared account as its converted incumbent (or a \
             resident moved in). Retiring the incumbent is a separate flow that does not exist \
             yet; only a Shared Sites tenant can be retired here. Nothing will be retired.",
            instance.id
        ));
    }
    if !instance.shared_sites {
        return Some(format!("{} is not a Shared Sites tenant.", instance.id));
    }
    None
}

/// Every provider resource the tenant's inventory names: its own claims in the account
/// inventory (not the account's shared Secrets Store) and each name its ledger holds a
/// receipt for. What the capability reads, and nothing else.
pub fn inventory(instance: &str, group: Option<&Group>, ledger: &Ledger) -> Vec<Resource> {
    let mut out: BTreeSet<Resource> = group
        .into_iter()
        .flat_map(|g| &g.claims)
        .filter(|c| c.owner == instance && c.resource.kind != Kind::SecretsStore)
        .map(|c| c.resource.clone())
        .collect();
    out.extend(receipts(ledger));
    out.into_iter().collect()
}

/// Whether planning needs the provider (and so the tenant's link, refreshed): only when its
/// inventory names a provider resource. An empty tenant is planned and applied without it.
pub fn needs_provider(instance: &str, group: Option<&Group>, ledger: &Ledger) -> bool {
    !inventory(instance, group, ledger).is_empty()
}

/// The provider resources pigeon's ledger holds a receipt for.
fn receipts(ledger: &Ledger) -> Vec<Resource> {
    let r = |kind, id: &str| Resource {
        kind,
        id: id.to_string(),
    };
    let mut out = Vec::new();
    out.extend(ledger.workers.iter().map(|(n, _)| r(Kind::Worker, n)));
    out.extend(ledger.buckets.iter().map(|n| r(Kind::Bucket, n)));
    out.extend(ledger.jobs_audit_buckets.iter().map(|n| r(Kind::Bucket, n)));
    out.extend(ledger.databases.iter().map(|n| r(Kind::Database, n)));
    out.extend(ledger.queues.iter().map(|n| r(Kind::Queue, n)));
    out.extend(ledger.domains.iter().map(|n| r(Kind::Domain, n)));
    out.extend(ledger.multipart.iter().map(|m| r(Kind::Token, &m.token)));
    out.extend(ledger.multipart_retired.iter().map(|t| r(Kind::Token, t)));
    out
}

/// The receipt pigeon's ledger holds for `resource`, as a proof line, if it holds one.
fn receipt(instance: &str, ledger: &Ledger, group: &Group, resource: &Resource) -> Option<String> {
    let name = resource.id.as_str();
    let at = |what: &str| Some(format!("receipt: ledger:{instance} {what}"));
    match resource.kind {
        Kind::Worker if ledger.workers.iter().any(|(n, _)| n == name) => at("workers"),
        Kind::Bucket if ledger.buckets.iter().any(|b| b == name) => at("buckets"),
        Kind::Bucket if ledger.jobs_audit_buckets.iter().any(|b| b == name) => {
            at("jobs_audit_buckets")
        }
        Kind::Database if ledger.databases.iter().any(|d| d == name) => at("databases"),
        Kind::Queue if ledger.queues.iter().any(|q| q == name) => at("queues"),
        Kind::Domain if ledger.domains.iter().any(|d| d == name) => at("domains"),
        // A Container application is made with the Data Worker it serves.
        Kind::ContainerApp => ledger
            .workers
            .iter()
            .find(|(w, _)| crate::instances::data_ingest_runtime::application_name(w) == name)
            .map(|(w, _)| format!("receipt: ledger:{instance} workers ({w}, which it serves)")),
        // A minted token is claimed only once its apply recorded it.
        Kind::Token if group.owner(resource).is_some_and(|c| c.owner == instance) => Some(format!(
            "receipt: the token's claim, recorded by {instance}'s apply"
        )),
        Kind::Token
            if ledger.multipart.as_ref().is_some_and(|m| m.token == name)
                || ledger.multipart_retired.iter().any(|t| t == name) =>
        {
            at("multipart")
        }
        _ => None,
    }
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Worker => "Worker",
        Kind::Bucket => "bucket",
        Kind::Domain => "custom domain",
        Kind::Database => "D1 database",
        Kind::Queue => "queue",
        Kind::SecretsStore => "Secrets Store",
        Kind::Secret => "secret",
        Kind::SecretPrefix => "secret namespace",
        Kind::Token => "API token",
        Kind::ContainerApp => "Container application",
    }
}

/// What another instance (a sibling, the incumbent, a resident or one moved away) holds of
/// `resource`: binds it, is served by it, or claims it.
fn held_elsewhere(
    instance: &str,
    group: &Group,
    others: &[Instance],
    resource: &Resource,
) -> Vec<String> {
    let mut out = Vec::new();
    let what = kind_name(resource.kind);
    let name = resource.id.as_str();
    if let Some(claim) = group.conflict(instance, resource) {
        out.push(format!(
            "{what} {name} overlaps {} {}, claimed by {}",
            kind_name(claim.resource.kind),
            claim.resource.id,
            claim.owner
        ));
    }
    for owner in group.reserved() {
        if owner.instance != instance && owner.resources.contains(resource) {
            out.push(format!(
                "{what} {name} is in {}'s reviewed footprint",
                owner.instance
            ));
        }
    }
    for o in others.iter().filter(|o| o.id != instance) {
        let bound = match resource.kind {
            Kind::Worker => o.worker.as_deref() == Some(name),
            Kind::Bucket => {
                o.sites.iter().any(|s| s.bucket == name)
                    || matches!(crate::data_store::read(o),
                        Some(crate::data_read::scope::Profile::Enabled { bucket, .. }) if bucket == name)
            }
            _ => false,
        } || super::resources(o).contains(resource);
        if bound {
            out.push(format!(
                "{what} {name} is bound to or served for instance {}",
                o.id
            ));
        }
    }
    out
}

/// The tenant retire plan for `instance`, given the account inventory (`None` when the
/// account has none), its ledger, what is there, and the other instances. `keep_link` keeps
/// the account link.
pub fn plan(
    instance: &Instance,
    group: Option<&Group>,
    ledger: &Ledger,
    seen: &Seen,
    others: &[Instance],
    keep_link: bool,
) -> Vec<Step> {
    plan_with(
        instance,
        group,
        ledger,
        seen,
        others,
        keep_link,
        &crate::instances::retire::SeenData::default(),
        false,
    )
}

/// [`plan`], with what is known of the Data store's B2 copy (`data`) and `discard_data`, as
/// the dedicated plan takes them (`retire::plan_with`).
#[allow(clippy::too_many_arguments)]
pub fn plan_with(
    instance: &Instance,
    group: Option<&Group>,
    ledger: &Ledger,
    seen: &Seen,
    others: &[Instance],
    keep_link: bool,
    data: &crate::instances::retire::SeenData,
    discard_data: bool,
) -> Vec<Step> {
    if let Some(why) = refusal(instance, group) {
        return vec![Step::Blocked { why }];
    }
    let id = instance.id.as_str();
    let mut steps = Vec::new();
    let blocked = |steps: &mut Vec<Step>, why: String| steps.push(Step::Blocked { why });

    for work in &seen.unfinished {
        blocked(
            &mut steps,
            format!("{work}: let it finish or stop it first"),
        );
    }
    if crate::data_store::mail_import_enabled(instance) {
        blocked(
            &mut steps,
            "a historical mail import is enabled: turn it off first".into(),
        );
    }

    let empty = Group::new(String::new());
    let g = group.unwrap_or(&empty);
    if let Some(active) = &g.active {
        blocked(
            &mut steps,
            format!(
                "a shared account apply for instance {} is active: retire when it finishes",
                active.instance
            ),
        );
    }

    let owned = |r: &Resource| g.owner(r).is_some_and(|c| c.owner == id);
    let owned_worker = |name: &str| {
        owned(&Resource {
            kind: Kind::Worker,
            id: name.into(),
        }) && ledger.workers.iter().any(|(n, _)| n == name)
    };
    let mut link_needed = false;
    for resource in inventory(id, group, ledger) {
        let what = kind_name(resource.kind);
        let name = resource.id.clone();
        let proved = receipt(id, ledger, g, &resource);
        if !owned(&resource) {
            match g.owner(&resource) {
                Some(claim) => blocked(
                    &mut steps,
                    format!(
                        "{what} {name} has a receipt in {id}'s ledger but is claimed by {}",
                        claim.owner
                    ),
                ),
                None => steps.push(Step::Keep {
                    what: what.into(),
                    name,
                    why: format!("it is not reserved to {id} in the account inventory"),
                }),
            }
            continue;
        }
        let held = held_elsewhere(id, g, others, &resource);
        if !held.is_empty() {
            for why in held {
                blocked(&mut steps, format!("{why}: retire or change it first"));
            }
            continue;
        }
        if !seen.provider_read {
            link_needed |= proved.is_some();
            continue;
        }
        let claim = format!("claim: {what} {name} reserved to {id}");
        let proof = |r: &str| format!("{claim}; {r}");
        let unreceipted = |steps: &mut Vec<Step>| {
            steps.push(Step::Blocked {
                why: format!(
                    "{what} {name} exists and is reserved to {id}, but pigeon has no receipt \
                     for it: reconcile it before retiring"
                ),
            })
        };
        match resource.kind {
            Kind::Worker => {
                let Some(w) = seen.workers.iter().find(|w| w.name == name && w.exists) else {
                    continue;
                };
                let Some(r) = &proved else {
                    unreceipted(&mut steps);
                    continue;
                };
                if w.workers_dev == Some(true) {
                    steps.push(Step::DisableWorkersDev {
                        name: name.clone(),
                        proof: proof(r),
                    });
                }
                steps.push(Step::DeleteWorker {
                    name,
                    proof: proof(r),
                });
            }
            Kind::Bucket => {
                let Some(b) = seen.buckets.iter().find(|b| b.name == name && b.exists) else {
                    continue;
                };
                let Some(r) = &proved else {
                    unreceipted(&mut steps);
                    continue;
                };
                let data = match crate::instances::retire::data_copy(
                    instance,
                    data,
                    &name,
                    b.objects,
                    discard_data,
                ) {
                    Ok(data) => data,
                    Err(why) => {
                        blocked(&mut steps, why);
                        continue;
                    }
                };
                if b.objects > 0 {
                    steps.push(Step::EmptyBucket {
                        name: name.clone(),
                        jurisdiction: b.jurisdiction.clone(),
                        objects: b.objects,
                        more: b.more,
                        proof: proof(r),
                        data,
                    });
                }
                steps.push(Step::DeleteBucket {
                    name,
                    jurisdiction: b.jurisdiction.clone(),
                    proof: proof(r),
                });
            }
            Kind::Database | Kind::Queue | Kind::ContainerApp => {
                let listed = match resource.kind {
                    Kind::Database => &seen.databases,
                    Kind::Queue => &seen.queues,
                    _ => &seen.apps,
                };
                let Some(found) = listed.iter().find(|n| n.name == name) else {
                    continue;
                };
                let (Some(r), Some(pid)) = (&proved, found.id.clone()) else {
                    unreceipted(&mut steps);
                    continue;
                };
                let proof = proof(r);
                steps.push(match resource.kind {
                    Kind::Database => Step::DeleteDatabase {
                        name,
                        id: pid,
                        proof,
                    },
                    Kind::Queue => Step::DeleteQueue {
                        name,
                        id: pid,
                        proof,
                    },
                    _ => Step::DeleteContainerApp {
                        name,
                        id: pid,
                        proof,
                    },
                });
            }
            Kind::Domain => {
                let Some(d) = seen
                    .domains
                    .iter()
                    .find(|d| d.hostname.eq_ignore_ascii_case(&name) && d.service.is_some())
                else {
                    continue;
                };
                let service = d.service.clone().unwrap_or_default();
                if !owned_worker(&service) {
                    blocked(
                        &mut steps,
                        format!(
                            "custom domain {name} is served by Worker {service}, which is not \
                             {id}'s: it stays, and nothing is retired until it is resolved"
                        ),
                    );
                    continue;
                }
                let attached = g.owner(&resource).and_then(|c| c.provider_id.clone());
                match (&proved, attached) {
                    (Some(r), Some(pid)) if d.provider_id.as_deref() == Some(pid.as_str()) => steps
                        .push(Step::DetachDomain {
                            hostname: name,
                            worker: service,
                            proof: format!("{claim} with attachment id {pid}; {r}"),
                        }),
                    _ => unreceipted(&mut steps),
                }
            }
            Kind::Secret | Kind::SecretPrefix => {
                let store = g.store_id().map(str::to_string);
                // The B2 backup's key stays with the backup (docs/plans/data-dehydrate.md).
                let backup_slot = super::tenant_backup_slot(instance);
                for s in seen.secrets.iter().filter(|s| match resource.kind {
                    Kind::Secret => s.name == name,
                    _ => covers(&resource, &s.name),
                }) {
                    if backup_slot.as_deref() == Some(s.name.as_str()) {
                        continue;
                    }
                    let by_claim = g
                        .owner(&Resource {
                            kind: Kind::Secret,
                            id: s.name.clone(),
                        })
                        .filter(|c| c.owner == id)
                        .and_then(|c| c.provider_id.clone());
                    let minted = ledger.multipart.as_ref().is_some_and(|m| m.slot == s.name);
                    let receipt = match (&by_claim, &s.id) {
                        (Some(pid), Some(sid)) if pid == sid => {
                            Some(format!("receipt: the slot's claim records secret id {pid}"))
                        }
                        (None, Some(_)) if minted => {
                            Some(format!("receipt: ledger:{id} multipart slot"))
                        }
                        _ => None,
                    };
                    match (receipt, &store, &s.id) {
                        (Some(r), Some(store), Some(sid)) => steps.push(Step::DeleteSecret {
                            store: store.clone(),
                            name: s.name.clone(),
                            id: sid.clone(),
                            proof: format!("claim: {what} {name} reserved to {id}; {r}"),
                        }),
                        _ => blocked(
                            &mut steps,
                            format!(
                                "secret {} exists in {what} {name}, reserved to {id}, but \
                                 pigeon has no receipt for it: reconcile it before retiring",
                                s.name
                            ),
                        ),
                    }
                }
            }
            Kind::Token => {
                if let Some(r) = &proved {
                    steps.push(Step::RevokeToken {
                        id: name,
                        proof: proof(r),
                    });
                }
            }
            Kind::SecretsStore => {}
        }
    }
    if link_needed {
        blocked(
            &mut steps,
            format!(
                "pigeon's receipts list provider resources for {id}, but its account link is \
                 not there to read and remove them: link it again first"
            ),
        );
    }

    // pigeon's state.
    if let Some(g) = group {
        let claims: Vec<Resource> = g
            .claims
            .iter()
            .filter(|c| c.owner == id)
            .map(|c| c.resource.clone())
            .collect();
        let zones: Vec<String> = g
            .tenant_zones
            .iter()
            .filter(|z| z.instance == id)
            .map(|z| z.zone.clone())
            .collect();
        let admitted = g.members.contains(id);
        for zone in &zones {
            steps.push(Step::Keep {
                what: "zone".into(),
                name: zone.clone(),
                why: format!(
                    "zones are never removed; only {id}'s ownership entry for it is dropped"
                ),
            });
        }
        if g.store_id().is_some() || g.claims.iter().any(|c| c.owner == SHARED) {
            steps.push(Step::Keep {
                what: "Secrets Store".into(),
                name: g.store_id().unwrap_or(super::STORE).into(),
                why: "the account's one store is shared, never a tenant's to remove".into(),
            });
        }
        steps.push(Step::Keep {
            what: "account".into(),
            name: g.account_id.clone(),
            why: "the shared account stays; retiring a tenant removes only what it owns".into(),
        });
        if admitted || !claims.is_empty() || !zones.is_empty() {
            steps.push(Step::ReleaseTenancy {
                account: g.account_id.clone(),
                revision: g.revision,
                admitted,
                claims,
                zones,
            });
        }
    }
    for (what, name, why) in crate::instances::retire::data_kept(instance, data) {
        steps.push(Step::Keep { what, name, why });
    }
    for u in &seen.site_users {
        steps.push(Step::RemoveSiteUser {
            id: u.id.clone(),
            host: u.host.clone(),
        });
    }
    steps.push(Step::ForgetKeys {
        keys: state_keys(id),
    });
    if seen.linked {
        if keep_link {
            steps.push(Step::Keep {
                what: "account link".into(),
                name: id.into(),
                why: "kept, as asked".into(),
            });
        } else {
            let shared_with: Vec<String> = seen
                .sibling_links
                .iter()
                .filter(|s| {
                    s.instance != id
                        && (s.linked_by_id.is_none()
                            || seen.linked_by_id.is_none()
                            || s.linked_by_id == seen.linked_by_id)
                })
                .map(|s| s.instance.clone())
                .collect();
            steps.push(if shared_with.is_empty() {
                Step::RevokeLink
            } else {
                Step::ForgetLink { shared_with }
            });
        }
    }
    steps.push(Step::RemoveRecord { id: id.into() });
    steps.sort_by_key(Step::phase);
    steps
}

/// The digest an approval binds: marked as a tenant retire, the instance, its record version,
/// the account, the account inventory's revision and the steps.
pub fn digest(
    instance: &Instance,
    account_id: Option<&str>,
    revision: Option<u64>,
    steps: &[Step],
) -> String {
    pigeon_core::oauth::hash(
        &json!({
            "retire": true,
            "shared_sites": true,
            "instance": instance.id,
            "version": instance.version,
            "account_id": account_id,
            "revision": revision,
            "steps": steps,
        })
        .to_string(),
    )
}

/// The plan as the person reads it: one line per step, each provider step with its proof.
pub fn describe(steps: &[Step]) -> Vec<Value> {
    steps
        .iter()
        .map(|s| {
            json!(match s {
                Step::Keep { what, name, why } => format!("keep {what} {name}: {why}"),
                Step::Blocked { why } => format!("stop: {why}"),
                Step::DetachDomain {
                    hostname,
                    worker,
                    proof,
                } => format!(
                    "stop serving {hostname}: detach the custom domain from Worker {worker} \
                     ({proof})"
                ),
                Step::DisableWorkersDev { name, proof } => {
                    format!("turn off {name}'s workers.dev address ({proof})")
                }
                Step::DeleteWorker { name, proof } => format!("delete Worker {name} ({proof})"),
                Step::DeleteQueue { name, proof, .. } => format!("delete queue {name} ({proof})"),
                Step::DeleteContainerApp { name, proof, .. } => {
                    format!("delete Container application {name} ({proof})")
                }
                Step::EmptyBucket {
                    name,
                    objects,
                    more,
                    proof,
                    data,
                    ..
                } => format!(
                    "{}{} ({proof})",
                    crate::instances::retire::empty_text(name, *objects, *more),
                    crate::instances::retire::copy_text(data)
                ),
                Step::DeleteBucket { name, proof, .. } => {
                    format!("delete R2 bucket {name} ({proof})")
                }
                Step::DeleteDatabase { name, proof, .. } => {
                    format!("delete D1 database {name} ({proof})")
                }
                Step::DeleteSecret { name, proof, .. } => {
                    format!("delete Secrets Store secret {name} ({proof})")
                }
                Step::RevokeToken { id, proof } => format!("revoke API token {id} ({proof})"),
                Step::ReleaseTenancy {
                    account,
                    revision,
                    admitted,
                    claims,
                    zones,
                } => {
                    let mut what = vec![format!("{} claims", claims.len())];
                    if *admitted {
                        what.push("its admission".into());
                    }
                    if !zones.is_empty() {
                        what.push(format!("its ownership of {}", zones.join(", ")));
                    }
                    format!(
                        "drop its reservations and admission ({}) from account {account}'s \
                         inventory at revision {revision}; siblings' entries are unchanged",
                        what.join(", ")
                    )
                }
                Step::RemoveSiteUser { id, host } =>
                    format!("remove site user {id} of {host}, with their passkeys and sessions"),
                Step::ForgetKeys { keys } =>
                    format!("remove its per-instance keys: {}", keys.join(", ")),
                Step::RevokeLink =>
                    "revoke its link: forget it and revoke its own grant; siblings' links are \
                     untouched"
                        .into(),
                Step::ForgetLink { shared_with } => format!(
                    "forget its link, keeping the grant: {} were linked by the same person",
                    shared_with.join(", ")
                ),
                Step::RemoveRecord { id } => format!("delete instance {id}'s record"),
            })
        })
        .collect()
}

/// The plan as the console's approval card reads it: each line with its kind.
pub fn summary_steps(steps: &[Step]) -> Vec<Value> {
    steps
        .iter()
        .zip(describe(steps))
        .map(|(s, text)| {
            let kind = match s {
                Step::Blocked { .. } => "stop",
                Step::Keep { .. } => "notice",
                _ => "remove",
            };
            json!({ "kind": kind, "text": text })
        })
        .collect()
}

/// A tenant retire run: the approved steps and which have been done, kept after each step
/// under `retire:{approval}` so a run that stopped resumes at the first step not done.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Journal {
    /// Always true: tells a tenant journal from a dedicated one under the same key.
    pub tenant: bool,
    pub instance: String,
    pub account_id: Option<String>,
    /// The caller the plan was approved for; only it may resume.
    pub caller_id: String,
    pub steps: Vec<Step>,
    pub done: Vec<bool>,
    /// What stopped the last run, if one stopped.
    #[serde(default)]
    pub failed: Option<String>,
}

impl Journal {
    /// A run of `steps`, none done: only the steps that remove something.
    pub fn new(instance: &str, account_id: Option<&str>, caller_id: &str, steps: &[Step]) -> Self {
        let steps: Vec<Step> = steps.iter().filter(|s| s.removes()).cloned().collect();
        Journal {
            tenant: true,
            instance: instance.into(),
            account_id: account_id.map(str::to_string),
            caller_id: caller_id.into(),
            done: vec![false; steps.len()],
            steps,
            failed: None,
        }
    }

    /// Whether `text`, a journal kept under `retire:{approval}`, is a tenant's.
    pub fn is_tenant(text: &str) -> bool {
        serde_json::from_str::<Value>(text).is_ok_and(|v| v["tenant"] == true)
    }

    /// The first step not done, if any.
    pub fn next(&self) -> Option<usize> {
        self.done.iter().position(|d| !d)
    }

    /// Records step `i` as done.
    pub fn finish(&mut self, i: usize) {
        if let Some(d) = self.done.get_mut(i) {
            *d = true;
        }
        self.failed = None;
    }

    /// Records that step `i` failed with `why`; it runs again on resume.
    pub fn fail(&mut self, i: usize, why: &str) {
        self.failed = Some(format!("step {} failed: {why}", i + 1));
    }

    /// Whether every step is done.
    pub fn complete(&self) -> bool {
        self.next().is_none()
    }

    /// Whether a step still to run acts on the account, so the tenant's link is needed (and
    /// refreshed). An empty tenant's run never needs it.
    pub fn needs_account(&self) -> bool {
        self.steps
            .iter()
            .zip(&self.done)
            .any(|(s, d)| !d && s.in_linked_account())
    }
}

impl Group {
    /// Drops `instance`'s admission, claims and zone ownership, as approved at `revision`.
    /// `Ok(false)` when there is nothing left of it (already released: a resumed run). Refused
    /// when the inventory moved on since the plan, or an apply is active, so a concurrent
    /// sibling write fails cleanly instead of being clobbered. Siblings' entries, the
    /// incumbent's and the account's shared store are left exactly as they are.
    pub fn retire_tenant(
        &mut self,
        instance: &str,
        revision: u64,
    ) -> std::result::Result<bool, String> {
        let held = self.members.contains(instance)
            || self.claims.iter().any(|c| c.owner == instance)
            || self.tenant_zones.iter().any(|z| z.instance == instance);
        if !held {
            return Ok(false);
        }
        if self.is_incumbent(instance) {
            return Err("The incumbent is not retired as a tenant.".into());
        }
        if self.revision != revision {
            return Err(
                "The account inventory changed since the retire plan was approved. Plan again."
                    .into(),
            );
        }
        if self.active.is_some() {
            return Err("A shared account apply is active. Try again when it finishes.".into());
        }
        self.advance()?;
        self.members.remove(instance);
        self.claims.retain(|c| c.owner != instance);
        self.tenant_zones.retain(|z| z.instance != instance);
        Ok(true)
    }
}
