//! Passkey-approved zone reservations for admitted tenants in the shared account inventory.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Method, Result};

use super::{
    Claim, Group, Kind, MEMBERSHIP_SCOPE, Resource, bad, cloudflare_id, evidence, group, linked_id,
};
use crate::{
    Context,
    console::write::Write,
    instances::{self, record::Instance},
    linked::{self, Link},
    users::{User, directory, person_of, require_admin},
};

pub const TOOL: &str = "shared_sites_zone_review";
pub const ACTION: &str = "shared-sites-zone-own";
pub(crate) const OP: &str = "cf.tenancy.zone_own";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TenantZone {
    pub instance: String,
    pub zone: String,
    pub zone_id: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub instance: String,
    pub account: String,
    pub zone: String,
    pub zone_id: String,
    pub version: u64,
    pub linked_ms: i64,
    pub revision: u64,
}

impl Target {
    pub(crate) fn valid(&self) -> bool {
        cloudflare_id(&self.account)
            && cloudflare_id(&self.zone_id)
            && self.linked_ms > 0
            && canonical_zone(&self.zone).as_deref() == Some(self.zone.as_str())
    }

    pub(crate) fn matches(&self, person: &str, record: &Instance, link: &Link) -> bool {
        self.valid()
            && self.instance == record.id
            && self.version == record.version
            && linked_id(record) == Some(self.account.as_str())
            && self.instance == link.instance
            && self.account == link.account_id
            && self.linked_ms == link.linked_ms
            && link.owned_by(person)
    }
}

fn canonical_zone(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    (pigeon_core::workers::valid_hostname(&name)
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
        }))
    .then_some(name)
}

fn listed(record: &Instance, zone: &str) -> bool {
    record
        .zones
        .iter()
        .any(|listed| listed.trim_end_matches('.').eq_ignore_ascii_case(zone))
}

/// DNS suffix matching on a label boundary, including the apex.
pub(super) fn within(host: &str, zone: &str) -> bool {
    let host = host.trim_end_matches('.');
    let zone = zone.trim_end_matches('.');
    host.eq_ignore_ascii_case(zone)
        || (host.len() > zone.len()
            && host.as_bytes()[host.len() - zone.len() - 1] == b'.'
            && host.as_bytes()[host.len() - zone.len()..].eq_ignore_ascii_case(zone.as_bytes()))
}

fn intersects(left: &str, right: &str) -> bool {
    within(left, right) || within(right, left)
}

impl Group {
    /// An owned zone's verified provider ID. Tenants do not gain incumbent privileges.
    pub fn tenant_zone(&self, instance: &str, zone: &str) -> Option<&str> {
        self.tenant_zones
            .iter()
            .find(|owned| {
                owned.instance == instance
                    && owned.zone.eq_ignore_ascii_case(zone.trim_end_matches('.'))
            })
            .map(|owned| owned.zone_id.as_str())
    }

    pub(super) fn tenant_zone_conflict(
        &self,
        instance: &str,
        zone: &str,
        zone_id: Option<&str>,
    ) -> Option<&TenantZone> {
        self.tenant_zones.iter().find(|owned| {
            owned.instance != instance
                && (zone_id == Some(owned.zone_id.as_str()) || intersects(&owned.zone, zone))
        })
    }

    pub(super) fn tenant_domain_conflict(&self, instance: &str, host: &str) -> Option<Claim> {
        self.tenant_zones
            .iter()
            .find(|owned| owned.instance != instance && within(host, &owned.zone))
            .map(|owned| Claim {
                resource: Resource::new(Kind::Domain, &owned.zone),
                owner: owned.instance.clone(),
                provider_id: None,
            })
    }

    /// Checks a candidate inside the same Directory operation as its eventual write. The
    /// current revision and active apply lease make this exclusive with sibling claims.
    pub fn check_tenant_zone(
        &self,
        record: &Instance,
        zone: &str,
        zone_id: &str,
        revision: u64,
    ) -> std::result::Result<(), String> {
        if self.revision != revision || self.active.is_some() {
            return Err(
                "The account inventory changed or has an active apply. Review again.".into(),
            );
        }
        if !record.shared_sites
            || linked_id(record) != Some(self.account_id.as_str())
            || !self.members.contains(&record.id)
        {
            return Err("The instance is not an admitted tenant in this exact account.".into());
        }
        if canonical_zone(zone).as_deref() != Some(zone)
            || !cloudflare_id(zone_id)
            || !listed(record, zone)
        {
            return Err("Select a verified zone listed in the approved tenant record.".into());
        }
        if let Some(owner) = self.tenant_zone_conflict(&record.id, zone, Some(zone_id)) {
            return Err(format!(
                "Zone {zone} overlaps a zone reserved to {}.",
                owner.instance
            ));
        }
        for owner in self.reserved() {
            if owner.zones.contains(zone_id)
                || owner
                    .zone_names
                    .iter()
                    .chain(&owner.arriving)
                    .any(|name| intersects(name, zone))
            {
                return Err(format!(
                    "Zone {zone} overlaps a zone reserved to {}.",
                    owner.instance
                ));
            }
            if !owner.zones.is_empty() && owner.zone_names.is_empty() {
                return Err("A reserved footprint has no reviewed zone names. Re-review it before reserving a tenant zone.".into());
            }
        }
        if let Some(claim) = self.claims.iter().find(|claim| {
            claim.owner != record.id
                && claim.resource.kind == Kind::Domain
                && within(&claim.resource.id, zone)
        }) {
            return Err(format!(
                "Zone {zone} contains {} reserved to {}.",
                claim.resource.id, claim.owner
            ));
        }
        if self.tenant_zones.iter().any(|owned| {
            (owned.zone == zone || owned.zone_id == zone_id)
                && (owned.zone != zone || owned.zone_id != zone_id)
        }) {
            return Err("The recorded zone name and provider ID no longer match.".into());
        }
        Ok(())
    }

    pub fn reserve_tenant_zone(
        &mut self,
        record: &Instance,
        zone: &str,
        zone_id: &str,
        revision: u64,
    ) -> std::result::Result<(), String> {
        self.check_tenant_zone(record, zone, zone_id, revision)?;
        if self.tenant_zone(&record.id, zone).is_none() {
            self.advance()?;
            self.tenant_zones.push(TenantZone {
                instance: record.id.clone(),
                zone: zone.into(),
                zone_id: zone_id.into(),
            });
        }
        Ok(())
    }
}

async fn observe(
    cx: &Context<'_>,
    host: &str,
    person: &User,
    instance: &str,
    zone: &str,
) -> Result<(Target, bool)> {
    require_admin(cx.env, person, "shared Sites zone ownership").await?;
    let zone = canonical_zone(zone).ok_or_else(|| bad("Select a valid DNS zone."))?;
    let record = instances::one(cx.env, instance)
        .await?
        .ok_or_else(|| bad("Unknown instance."))?;
    let account_id = linked_id(&record)
        .filter(|id| record.shared_sites && *id != cx.account.id)
        .ok_or_else(|| bad("This instance must be a Shared Sites tenant in a linked account."))?;
    if !listed(&record, &zone) {
        return Err(bad("Select a zone listed in the approved tenant record."));
    }
    let inventory = group(cx.env, account_id)
        .await?
        .filter(|group| group.members.contains(instance))
        .ok_or_else(|| bad("Admit the instance to this shared Sites account first."))?;
    let link = linked::link(cx.env, instance)
        .await?
        .filter(|link| {
            link.instance == instance && link.account_id == account_id && link.owned_by(&person.id)
        })
        .ok_or_else(|| {
            bad("The Cloudflare administrator reviewing ownership must own this exact OAuth link.")
        })?;
    if let Some(why) = linked::capability_refusal(instance, MEMBERSHIP_SCOPE, link.scope.as_deref())
    {
        return Err(bad(why));
    }
    let account = linked::account_for(cx.env, host, instance).await?;
    if account.id != account_id {
        return Err(bad("The linked Cloudflare account changed."));
    }
    let token = super::conversion::verify_admin(&account).await?;
    let zones = pigeon_core::cloudflare::call(
        token,
        Method::Get,
        &format!("/zones?account.id={account_id}&name={zone}"),
        None,
    )
    .await?;
    let zone_id = evidence::exact_zone(account_id, &zone, &zones)?;
    inventory
        .check_tenant_zone(&record, &zone, &zone_id, inventory.revision)
        .map_err(bad)?;
    let owned = inventory.tenant_zone(instance, &zone).is_some();
    Ok((
        Target {
            instance: instance.into(),
            account: account_id.into(),
            zone,
            zone_id,
            version: record.version,
            linked_ms: link.linked_ms,
            revision: inventory.revision,
        },
        owned,
    ))
}

pub(crate) async fn status(
    cx: &Context<'_>,
    host: &str,
    instance: &str,
    zone: &str,
) -> Result<Value> {
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("Zone ownership review needs the linked administrator."))?;
    let (target, owned) = observe(cx, host, person, instance, zone).await?;
    let checks = [
        "Admitted tenant and listed zone",
        "Active zone in the linked Cloudflare account",
        "Accepted Cloudflare administrator membership",
        "No overlapping zone or sibling hostname reservation",
    ]
    .map(|label| json!({"label":label,"ok":true}));
    Ok(json!({
        "instance": target.instance, "account": target.account, "zone": target.zone,
        "zone_id": target.zone_id, "owned": owned, "checks": checks,
        "target": (!owned).then_some(&target),
    }))
}

pub(crate) async fn write(
    cx: &Context<'_>,
    host: &str,
    write: &Write<'_>,
    apply: bool,
) -> Result<Value> {
    let target: Target = serde_json::from_value(write.target.clone())?;
    let (fresh, owned) = observe(cx, host, write.person, &target.instance, &target.zone).await?;
    if owned || fresh != target {
        return Err(bad(
            "The record, link, inventory or zone changed. Review again.",
        ));
    }
    if apply {
        super::success(
            directory(
                cx.env,
                OP,
                json!({"target":target,"person":write.person.id}),
            )
            .await?,
        )?;
        return Ok(
            json!({"message":"The tenant now owns this zone in Pigeon's account inventory."}),
        );
    }
    Ok(json!({
        "instance":target.instance, "account":target.account, "zone":target.zone,
        "effect":"Reserve the zone in Pigeon. Cloudflare routing and DNS receive no writes.",
    }))
}
