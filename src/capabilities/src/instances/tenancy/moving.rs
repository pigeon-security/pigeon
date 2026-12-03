//! Moving an incumbent-style instance between two linked accounts' inventories
//! (docs/plans/instance-account-move.md). Pure: the Directory checks the approved identities and
//! then applies both halves in one call, so neither account can see half a move.

use std::collections::BTreeSet;

use super::{Adoption, Claim, Departed, Group, Incumbent, Kind, Resource, incumbent_resources};
use crate::instances::record::Instance;

impl Group {
    /// The source half: `instance` leaves this account. Its claims stay, and its footprint
    /// (implied names, zone names) stays reserved as departed until a separate cleanup, so a
    /// tenant can neither take its names nor reserve mail in its zones. Tenants' memberships and
    /// claims are untouched; the account continues with no incumbent when it was the incumbent.
    pub fn release_moved(
        &mut self,
        instance: &str,
        to_account: &str,
        reviewed_revision: u64,
        time: i64,
    ) -> Result<Incumbent, String> {
        if self.active.is_some() || self.revision != reviewed_revision {
            return Err("The source account inventory changed or has an active apply.".into());
        }
        if to_account == self.account_id || !super::cloudflare_id(to_account) {
            return Err("Choose a different, exact destination account.".into());
        }
        let owner = if self
            .incumbent
            .as_ref()
            .is_some_and(|owner| owner.instance == instance)
        {
            self.incumbent.take()
        } else {
            self.residents
                .iter()
                .position(|owner| owner.instance == instance)
                .map(|at| self.residents.remove(at))
        }
        .ok_or("Only the account's incumbent or a moved resident can move to another account.")?;
        self.departed.push(Departed {
            owner: owner.clone(),
            account: to_account.into(),
            moved_ms: time,
        });
        self.advance()?;
        Ok(owner)
    }

    /// The destination half: `record` (already naming this account) joins as a resident beside
    /// the account's incumbent. Its staged Worker and bucket, which a completed stage reserved
    /// for it, become its applied footprint; every other name its record derives is reserved
    /// for it now, before any provider write. Its zones are arriving until a re-review sees them
    /// active in this account.
    pub fn admit_moved(
        &mut self,
        record: &Instance,
        from: &Incumbent,
        staged: &[Resource],
        reviewed_revision: u64,
        stamp: Adoption,
    ) -> Result<(), String> {
        if self.active.is_some() || self.revision != reviewed_revision {
            return Err("The destination account inventory changed or has an active apply.".into());
        }
        if record.shared_sites
            || super::linked_id(record) != Some(self.account_id.as_str())
            || from.instance != record.id
        {
            return Err("The moved record must name this account and stay dedicated.".into());
        }
        if self.incumbent.is_none() {
            return Err("The destination account needs its own incumbent.".into());
        }
        if self.entry(&record.id).is_some()
            || self.members.contains(&record.id)
            || self
                .departed
                .iter()
                .any(|gone| gone.owner.instance == record.id)
        {
            return Err("This instance already has ownership in the destination account.".into());
        }
        // Exactly the staged claims: one Worker and one bucket, both the source's, and named
        // by the moved record.
        let staged: BTreeSet<_> = staged.iter().cloned().collect();
        let owned: BTreeSet<_> = self
            .claims
            .iter()
            .filter(|claim| claim.owner == record.id)
            .map(|claim| claim.resource.clone())
            .collect();
        let worker = staged.iter().find(|r| r.kind == Kind::Worker);
        let bucket = staged.iter().find(|r| r.kind == Kind::Bucket);
        let (Some(worker), Some(bucket)) = (worker, bucket) else {
            return Err("The move needs the staged Worker and bucket.".into());
        };
        if staged.len() != 2 || owned != staged {
            return Err("The staged claims in the destination do not match the stage.".into());
        }
        if record.worker.as_deref() != Some(worker.id.as_str())
            || record.sites.iter().any(|site| site.bucket != bucket.id)
        {
            return Err("The moved record must serve the staged Worker and bucket.".into());
        }
        let wanted: BTreeSet<_> = incumbent_resources(record)
            .into_iter()
            .chain(staged.iter().cloned())
            .collect();
        for resource in &wanted {
            if let Some(claim) = self.conflict(&record.id, resource) {
                return Err(format!(
                    "{} is reserved by instance {}.",
                    resource.id, claim.owner
                ));
            }
        }
        let zones: BTreeSet<String> = record.zones.iter().cloned().collect();
        for zone in &zones {
            if let Some(owner) = self.tenant_zone_conflict(&record.id, zone, None) {
                return Err(format!(
                    "Zone {zone} overlaps a zone reserved to {}.",
                    owner.instance
                ));
            }
            let inside = |name: &str| name == zone || name.ends_with(&format!(".{zone}"));
            if let Some(other) = self.reserved().find(|owner| {
                owner
                    .zone_names
                    .iter()
                    .chain(&owner.arriving)
                    .any(|name| inside(name) || zone.ends_with(&format!(".{name}")))
            }) {
                return Err(format!(
                    "Zone {zone} overlaps a zone reserved to {}.",
                    other.instance
                ));
            }
            if let Some(claim) = self.claims.iter().find(|claim| {
                claim.owner != record.id
                    && claim.resource.kind == Kind::Domain
                    && inside(&claim.resource.id)
            }) {
                return Err(format!(
                    "Zone {zone} contains {} owned by {}.",
                    claim.resource.id, claim.owner
                ));
            }
        }
        self.advance()?;
        for resource in &wanted {
            if self.owner(resource).is_none() {
                let owner = if resource.kind == Kind::SecretsStore {
                    super::SHARED.into()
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
        self.residents.push(Incumbent {
            instance: record.id.clone(),
            record_version: record.version,
            resources: staged.into_iter().collect(),
            publisher_mint: false,
            runtime: None,
            adoption: Some(stamp),
            review: None,
            zones: BTreeSet::new(),
            zone_names: BTreeSet::new(),
            arriving: zones,
        });
        Ok(())
    }

    /// Record a resource the active, approved zone-move copy just created for a resident:
    /// only a name already reserved for it (docs/plans/instance-account-move.md).
    pub fn resident_owns(&self, instance: &str, resource: &Resource) -> bool {
        self.residents
            .iter()
            .any(|owner| owner.instance == instance)
            && self
                .owner(resource)
                .is_some_and(|claim| claim.owner == instance)
            && self.conflict(instance, resource).is_none()
    }
}
