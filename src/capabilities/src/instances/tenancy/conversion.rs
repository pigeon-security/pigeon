//! In-place adoption records a verified incumbent without changing provider resources.

use std::collections::BTreeSet;

use pigeon_core::{Account, approval::canonical, oauth::hash};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Method, Result};

use super::{
    Adoption, Claim, Group, IncumbentReview, Kind, MEMBERSHIP_SCOPE, Resource, bad, evidence,
    group, linked_id, provider_admin,
};
use crate::{
    Context,
    instances::{self, data_ingest_runtime, plan, record::Instance},
    linked::{self, AccountUse, Link},
    membership::{self, Role},
    users::{User, directory, person_of, require_admin},
};

pub const TOOL: &str = "shared_sites_conversion_status";
pub const ACTION: &str = "shared-sites-convert";
pub const REVIEW_TOOL: &str = "shared_sites_incumbent_review";
pub const REVIEW_ACTION: &str = "shared-sites-incumbent-review";

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub instance: String,
    pub account: String,
    pub version: u64,
    pub linked_ms: i64,
    pub ledger_digest: String,
    pub evidence_digest: String,
}

impl Target {
    fn stamp(&self, converted_ms: i64) -> Adoption {
        Adoption {
            linked_ms: self.linked_ms,
            ledger_digest: self.ledger_digest.clone(),
            evidence_digest: self.evidence_digest.clone(),
            converted_ms,
        }
    }

    pub(crate) fn valid(&self) -> bool {
        let digest = |value: &str| {
            value.len() == 43
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        };
        !self.instance.is_empty()
            && self.instance.len() <= 64
            && super::cloudflare_id(&self.account)
            && self.linked_ms > 0
            && digest(&self.ledger_digest)
            && digest(&self.evidence_digest)
    }
}

#[derive(Serialize)]
struct Inventory {
    provider: evidence::Evidence,
    runtime: Option<data_ingest_runtime::Ownership>,
}

fn proof_digest(inventory: &Inventory) -> String {
    hash(&canonical(&json!(inventory)))
}

pub(super) async fn verify_admin(account: &Account) -> Result<&str> {
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The linked grant is unavailable."))?;
    let response = pigeon_core::cloudflare::call(
        token,
        Method::Get,
        "/memberships?status=accepted&per_page=50",
        None,
    )
    .await
    .map_err(|_| {
        bad("Could not verify Cloudflare administrator membership. Check Memberships Read.")
    })?;
    if !provider_admin(&response, &account.id) {
        return Err(bad(
            "Cloudflare did not confirm administrator membership in this exact account.",
        ));
    }
    Ok(token)
}

/// Whether zone `name` is active in `account` now: absent, or added and still pending (as it
/// is while a Registrar move waits), is `false`; anything ambiguous or in another account fails
/// the review.
pub(crate) async fn zone_present(account: &Account, name: &str) -> Result<bool> {
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The linked grant is unavailable."))?;
    let found = pigeon_core::cloudflare::call(
        token,
        Method::Get,
        &format!("/zones?account.id={}&name={name}", account.id),
        None,
    )
    .await?;
    if found.as_array().is_some_and(Vec::is_empty) {
        return Ok(false);
    }
    if let Some([zone]) = found.as_array().map(Vec::as_slice)
        && zone["name"] == name
        && zone["account"]["id"] == account.id.as_str()
        && zone["status"] != "active"
    {
        return Ok(false);
    }
    evidence::exact_zone(&account.id, name, &found).map(|_| true)
}

async fn observe(
    cx: &Context<'_>,
    host: &str,
    instance: &str,
    person: &User,
) -> Result<Option<(Target, Inventory)>> {
    require_admin(cx.env, person, "convert a shared Sites account").await?;
    let record = instances::one(cx.env, instance)
        .await?
        .ok_or_else(|| bad("Unknown instance."))?;
    let account_id = linked_id(&record)
        .filter(|id| !record.shared_sites && *id != cx.account.id)
        .ok_or_else(|| {
            bad("Conversion needs an approved dedicated record with its exact linked account ID.")
        })?;
    if let Some(current) = group(cx.env, account_id).await? {
        if current.is_adopted(instance) {
            return Ok(None);
        }
        return Err(bad(
            "The account already has a separate ownership inventory.",
        ));
    }
    if linked::account_use(cx.env, instance, account_id).await? != AccountUse::Dedicated {
        return Err(bad(
            "Could not confirm exclusive existing ownership of this account.",
        ));
    }
    let link = linked::link(cx.env, instance)
        .await?
        .filter(|link| {
            link.instance == instance && link.account_id == account_id && link.owned_by(&person.id)
        })
        .ok_or_else(|| {
            bad("Use the authenticated administrator who owns this exact OAuth link.")
        })?;
    if let Some(why) = linked::capability_refusal(instance, MEMBERSHIP_SCOPE, link.scope.as_deref())
    {
        return Err(bad(why));
    }
    let account = linked::account_for(cx.env, host, instance).await?;
    if account.id != account_id {
        return Err(bad("The linked Cloudflare account changed."));
    }
    let token = verify_admin(&account).await?;
    let raw = directory(
        cx.env,
        "setting.get",
        json!({"key":plan::ledger_key(instance)}),
    )
    .await?;
    let raw = raw
        .as_str()
        .ok_or_else(|| bad("An existing provisioning ledger is required."))?;
    let ledger: plan::Ledger = serde_json::from_str(raw)?;
    let runtime = if let Some(configured) = data_ingest_runtime::configured(&record) {
        Some(
            data_ingest_runtime::observe_owned(
                token,
                account_id,
                &crate::data_store::store_name(&record),
                configured,
            )
            .await?,
        )
    } else {
        None
    };
    let provider = evidence::inspect(&account, &record, &ledger).await?;
    let inventory = Inventory { provider, runtime };
    let target = Target {
        instance: instance.into(),
        account: account.id,
        version: record.version,
        linked_ms: link.linked_ms,
        ledger_digest: hash(raw),
        evidence_digest: proof_digest(&inventory),
    };
    let _ = adopted(
        &record,
        &ledger,
        &inventory.provider,
        inventory.runtime.clone(),
        target.stamp(0),
    )
    .map_err(bad)?;
    Ok(Some((target, inventory)))
}

pub(crate) async fn status(cx: &Context<'_>, host: &str, instance: &str) -> Result<Value> {
    let caller = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("Conversion review needs the linked administrator."))?;
    let Some((target, inventory)) = observe(cx, host, instance, caller).await? else {
        return Ok(json!({"converted":true,"target":null}));
    };
    Ok(json!({
        "converted":false, "target":target, "evidence":inventory.provider,
        "changes":["Record and reserve the verified incumbent ownership in Pigeon."],
        "effect":"Cloudflare Workers, R2, hostnames, DNS, and Email Routing receive no writes."
    }))
}

pub(crate) async fn write(
    cx: &Context<'_>,
    host: &str,
    write: &crate::console::write::Write<'_>,
    apply: bool,
) -> Result<Value> {
    let target: Target = serde_json::from_value(write.target.clone())?;
    let (fresh, inventory) = observe(cx, host, &target.instance, write.person)
        .await?
        .ok_or_else(|| bad("This incumbent has already been converted."))?;
    if target != fresh {
        return Err(bad(
            "The record, link, ledger, or live provider evidence changed. Review again.",
        ));
    }
    if apply {
        super::success(
            directory(
                cx.env,
                "cf.tenancy.convert",
                json!({
                    "target":target, "person":write.person.id, "inventory":inventory
                }),
            )
            .await?,
        )?;
        return Ok(
            json!({"message":"Shared Sites ownership recorded. The incumbent stays on this account."}),
        );
    }
    Ok(
        json!({"instance":target.instance,"account":target.account,"effect":"Record existing ownership only."}),
    )
}

pub(crate) fn verify_target(
    target: &Target,
    person: &str,
    record: &instances::record::Instance,
    link: &Link,
    ledger_raw: &str,
    inventory: &Value,
) -> bool {
    target.valid()
        && target.instance == record.id
        && target.version == record.version
        && !record.shared_sites
        && linked_id(record) == Some(&target.account)
        && link.instance == target.instance
        && link.account_id == target.account
        && link.linked_ms == target.linked_ms
        && link.owned_by(person)
        && hash(ledger_raw) == target.ledger_digest
        && hash(&canonical(inventory)) == target.evidence_digest
}

pub(crate) fn keep(
    record: &instances::record::Instance,
    ledger_raw: &str,
    inventory: &Value,
    target: &Target,
    time: i64,
) -> Result<Group> {
    let ledger = serde_json::from_str(ledger_raw)?;
    let provider = serde_json::from_value(inventory["provider"].clone())?;
    let runtime = serde_json::from_value(inventory["runtime"].clone())?;
    adopted(record, &ledger, &provider, runtime, target.stamp(time)).map_err(bad)
}

fn adopted(
    record: &instances::record::Instance,
    ledger: &plan::Ledger,
    provider: &evidence::Evidence,
    runtime: Option<data_ingest_runtime::Ownership>,
    stamp: Adoption,
) -> std::result::Result<Group, String> {
    let mut group = Group::with_incumbent(record, ledger, runtime)?;
    let incumbent = group
        .incumbent
        .as_mut()
        .ok_or("Missing incumbent ownership.")?;
    incumbent.adoption = Some(stamp);
    incumbent.zone_names = provider
        .zones
        .iter()
        .map(|zone| zone.name.clone())
        .collect();
    incumbent.zones = provider
        .zones
        .iter()
        .map(|zone| zone.zone_id.clone())
        .collect();
    for claim in &mut group.claims {
        if claim.resource.kind == Kind::Domain {
            let domain = provider
                .domains
                .iter()
                .find(|d| d.hostname == claim.resource.id)
                .ok_or("A ledger domain lacks verified live ownership.")?;
            claim.provider_id = Some(domain.provider_id.clone());
        }
    }
    group.advance()?;
    Ok(group)
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewTarget {
    pub ownership: Target,
    pub revision: u64,
}

#[derive(Deserialize, Serialize)]
struct ReviewInventory {
    provider: evidence::Evidence,
    containers: Vec<Value>,
}

async fn observe_review(
    cx: &Context<'_>,
    host: &str,
    instance: &str,
    person: &User,
) -> Result<Option<(ReviewTarget, ReviewInventory)>> {
    membership::require(cx.env, person, Some(instance), Role::Owner).await?;
    let record = instances::one(cx.env, instance)
        .await?
        .ok_or_else(|| bad("Unknown instance."))?;
    let account_id = linked_id(&record)
        .ok_or_else(|| bad("Re-review needs the exact linked Cloudflare account."))?;
    let current = group(cx.env, account_id)
        .await?
        .ok_or_else(|| bad("This account has no incumbent ownership inventory."))?;
    let incumbent = current
        .entry(instance)
        .ok_or_else(|| bad("This instance is not the incumbent of its linked account."))?;
    if incumbent.reviewed_at(record.version) {
        return Ok(None);
    }
    if current.active.is_some() {
        return Err(bad(
            "A shared Sites apply is active. Review again when it finishes.",
        ));
    }
    current.check_incumbent_record(&record).map_err(bad)?;
    let link = linked::link(cx.env, instance)
        .await?
        .filter(|link| {
            link.instance == instance && link.account_id == account_id && link.owned_by(&person.id)
        })
        .ok_or_else(|| bad("Use the instance owner who owns this exact OAuth link."))?;
    if let Some(why) = linked::capability_refusal(instance, MEMBERSHIP_SCOPE, link.scope.as_deref())
    {
        return Err(bad(why));
    }
    let account = linked::account_for(cx.env, host, instance).await?;
    if account.id != account_id {
        return Err(bad("The linked Cloudflare account changed."));
    }
    let token = verify_admin(&account).await?;
    let raw = directory(
        cx.env,
        "setting.get",
        json!({"key":plan::ledger_key(instance)}),
    )
    .await?;
    let raw = raw
        .as_str()
        .ok_or_else(|| bad("An existing provisioning ledger is required."))?;
    let ledger: plan::Ledger = serde_json::from_str(raw)?;
    // A moved resident's zones that have not arrived yet are left out of the evidence, and
    // stay arriving (docs/plans/instance-account-move.md).
    let mut observed_record = record.clone();
    for name in &incumbent.arriving {
        if !zone_present(&account, name).await? {
            observed_record.zones.retain(|zone| zone != name);
        }
    }
    let provider =
        evidence::reinspect(&account, &observed_record, &ledger, &incumbent.zones).await?;
    if data_ingest_runtime::configured(&record).is_some() {
        current
            .observe_container_apps(&record, &ledger, token)
            .await?;
    }

    // Pin the live identities of retained applications. The desired pin in the new
    // record may differ from the deployed pin until the separately approved apply.
    let mut containers = Vec::new();
    for (worker, _) in &ledger.workers {
        let name = data_ingest_runtime::application_name(worker);
        let claim = Resource::new(Kind::ContainerApp, &name);
        let converted = incumbent
            .runtime
            .as_ref()
            .filter(|runtime| &runtime.worker == worker);
        if converted.is_none()
            && current
                .owner(&claim)
                .is_none_or(|claim| claim.owner != instance)
        {
            continue;
        }
        let namespace = data_ingest_runtime::worker_namespace(token, account_id, worker).await?;
        let app = if let Some(namespace) = namespace.as_deref() {
            data_ingest_runtime::application(token, account_id, worker, namespace).await?
        } else {
            None
        };
        if converted.is_some_and(|runtime| {
            namespace.as_deref() != Some(&runtime.namespace) || app.is_none()
        }) {
            return Err(bad(
                "The converted Container application or its namespace changed.",
            ));
        }
        if let Some(app) = app {
            containers.push(json!({
                "worker": worker, "namespace": namespace, "application": app["name"],
                "configuration": app["configuration"],
            }));
        }
    }
    let inventory = ReviewInventory {
        provider,
        containers,
    };
    let target = ReviewTarget {
        revision: current.revision,
        ownership: Target {
            instance: instance.into(),
            account: account.id,
            version: record.version,
            linked_ms: link.linked_ms,
            ledger_digest: hash(raw),
            evidence_digest: hash(&canonical(&json!(inventory))),
        },
    };
    reviewed(current, &record, &inventory, &target, 0).map_err(bad)?;
    Ok(Some((target, inventory)))
}

pub(crate) async fn review_status(cx: &Context<'_>, host: &str, instance: &str) -> Result<Value> {
    let caller = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("Re-review needs the instance owner."))?;
    let Some((target, inventory)) = observe_review(cx, host, instance, caller).await? else {
        return Ok(json!({"reviewed":true}));
    };
    Ok(json!({
        "reviewed":false, "target":target, "evidence":inventory.provider,
        "effect":"Approve planning for the saved record and retain the incumbent's verified ownership."
    }))
}

pub(crate) async fn write_review(
    cx: &Context<'_>,
    host: &str,
    write: &crate::console::write::Write<'_>,
    apply: bool,
) -> Result<Value> {
    let target: ReviewTarget = serde_json::from_value(write.target.clone())?;
    let (fresh, inventory) = observe_review(cx, host, &target.ownership.instance, write.person)
        .await?
        .ok_or_else(|| bad("This record was already reviewed."))?;
    if target != fresh {
        return Err(bad(
            "The record, group, link, ledger or live provider evidence changed. Review again.",
        ));
    }
    if apply {
        super::success(
            directory(
                cx.env,
                "cf.tenancy.rereview",
                json!({
                    "target":target, "person":write.person.id, "inventory":inventory
                }),
            )
            .await?,
        )?;
        return Ok(
            json!({"message":"Incumbent changes reviewed. Provisioning can now be planned."}),
        );
    }
    Ok(json!({
        "instance":target.ownership.instance, "account":target.ownership.account,
        "effect":"Record verified ownership and authorize planning for this record version."
    }))
}

pub(crate) fn keep_review(
    group: Group,
    record: &Instance,
    inventory: &Value,
    target: &ReviewTarget,
    time: i64,
) -> Result<Group> {
    let inventory = serde_json::from_value(inventory.clone())?;
    reviewed(group, record, &inventory, target, time).map_err(bad)
}

fn reviewed(
    group: Group,
    record: &Instance,
    inventory: &ReviewInventory,
    target: &ReviewTarget,
    time: i64,
) -> std::result::Result<Group, String> {
    group.rereview(
        record,
        &inventory.provider,
        target.revision,
        IncumbentReview {
            linked_ms: target.ownership.linked_ms,
            ledger_digest: target.ownership.ledger_digest.clone(),
            evidence_digest: target.ownership.evidence_digest.clone(),
            reviewed_ms: time,
        },
    )
}

impl Group {
    /// Advance the record version and ownership revision from reviewed provider evidence.
    /// Consumes the previous group so a rejected review cannot leave partial changes.
    pub fn rereview(
        mut self,
        record: &Instance,
        provider: &evidence::Evidence,
        revision: u64,
        stamp: IncumbentReview,
    ) -> std::result::Result<Self, String> {
        let group = &mut self;
        if group.revision != revision || group.active.is_some() {
            return Err("The account inventory changed or has an active apply.".into());
        }
        group.check_incumbent_record(record)?;
        let incumbent = group
            .entry(&record.id)
            .cloned()
            .ok_or("Missing incumbent ownership.")?;
        if incumbent.record_version > record.version || incumbent.reviewed_at(record.version) {
            return Err("This record was already reviewed.".into());
        }
        let observed = provider
            .workers
            .iter()
            .map(|row| Resource::new(Kind::Worker, &row.name))
            .chain(
                provider
                    .buckets
                    .iter()
                    .map(|row| Resource::new(Kind::Bucket, &row.name)),
            )
            .chain(
                provider
                    .databases
                    .iter()
                    .map(|row| Resource::new(Kind::Database, &row.name)),
            )
            .chain(
                provider
                    .queues
                    .iter()
                    .map(|row| Resource::new(Kind::Queue, &row.name)),
            )
            .chain(
                provider
                    .domains
                    .iter()
                    .map(|row| Resource::new(Kind::Domain, &row.hostname)),
            );
        for resource in observed {
            if group
                .owner(&resource)
                .is_none_or(|claim| claim.owner != record.id)
            {
                return Err(format!(
                    "{} has no incumbent claim in the shared account.",
                    resource.id
                ));
            }
        }
        let zones: BTreeSet<_> = provider
            .zones
            .iter()
            .map(|zone| zone.zone_id.clone())
            .collect();
        if !incumbent.zones.is_subset(&zones) {
            return Err("A reserved zone changed or disappeared.".into());
        }
        for zone in &provider.zones {
            if let Some(owner) =
                group.tenant_zone_conflict(&record.id, &zone.name, Some(&zone.zone_id))
            {
                return Err(format!(
                    "Zone {} overlaps a zone reserved to {}.",
                    zone.name, owner.instance
                ));
            }
            for claim in &group.claims {
                if claim.owner != record.id
                    && claim.resource.kind == Kind::Domain
                    && (claim.resource.id == zone.name
                        || claim
                            .resource
                            .id
                            .strip_suffix(&zone.name)
                            .is_some_and(|label| label.ends_with('.')))
                {
                    return Err(format!(
                        "Zone {} contains {} owned by sibling {}.",
                        zone.name, claim.resource.id, claim.owner
                    ));
                }
            }
        }
        for domain in &provider.domains {
            let resource = Resource::new(Kind::Domain, &domain.hostname);
            if group.claims.iter().any(|claim| {
                claim.resource != resource
                    && claim.provider_id.as_deref() == Some(&domain.provider_id)
            }) {
                return Err(format!(
                    "Domain {} has a different shared account claim.",
                    domain.hostname
                ));
            }
            let claim = group
                .claims
                .iter_mut()
                .find(|claim| claim.resource == resource)
                .ok_or("Missing incumbent domain claim.")?;
            if claim
                .provider_id
                .as_ref()
                .is_some_and(|id| id != &domain.provider_id)
            {
                return Err(format!(
                    "Owned domain {} changed its provider identity.",
                    domain.hostname
                ));
            }
            claim.provider_id = Some(domain.provider_id.clone());
        }
        // The original publisher namespace remains reserved even when rotation is disabled.
        if incumbent.publisher_mint {
            let prefix = Resource::new(
                Kind::SecretPrefix,
                &instances::data_publisher::slot_prefix(&record.id),
            );
            if group.owner(&prefix).is_none() {
                group.claims.push(Claim {
                    resource: prefix,
                    owner: record.id.clone(),
                    provider_id: None,
                });
            }
        }
        let incumbent = group
            .entry_mut(&record.id)
            .ok_or("Missing incumbent ownership.")?;
        incumbent.record_version = record.version;
        incumbent.publisher_mint = super::super::data_mint::mints(record);
        incumbent.zone_names = provider
            .zones
            .iter()
            .map(|zone| zone.name.clone())
            .collect();
        // A moved resident's zone stays arriving until it is active here; only zones that were
        // arriving can stay so.
        let arrived = incumbent.zone_names.clone();
        incumbent.arriving.retain(|name| !arrived.contains(name));
        incumbent.zones = zones;
        incumbent.review = Some(stamp);
        group.advance()?;
        Ok(self)
    }
}

pub(crate) fn dedicated_key(account: &str) -> String {
    format!("cf-account-dedicated-write:{account}")
}

pub(crate) async fn dedicated_write<T>(
    env: &worker::Env,
    instance: &str,
    account: &str,
    version: Option<u64>,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    let token = pigeon_core::webauthn::random()?;
    let args = json!({"account":account,"instance":instance,"version":version,"token":token});
    super::success(directory(env, "cf.tenancy.dedicated.begin", args.clone()).await?)?;
    let result = operation.await;
    let released = directory(env, "cf.tenancy.dedicated.finish", args)
        .await
        .and_then(super::success);
    match (result, released) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}
