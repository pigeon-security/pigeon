//! In-place adoption records a verified incumbent without changing provider resources.

use pigeon_core::{Account, approval::canonical, oauth::hash};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Method, Result};

use super::{
    Adoption, Group, Kind, MEMBERSHIP_SCOPE, bad, evidence, group, linked_id, provider_admin,
};
use crate::{
    Context,
    instances::{self, data_ingest_runtime, plan},
    linked::{self, AccountUse, Link},
    users::{User, directory, person_of, require_admin},
};

pub const TOOL: &str = "shared_sites_conversion_status";
pub const ACTION: &str = "shared-sites-convert";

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

async fn verify_admin(account: &Account) -> Result<&str> {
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
