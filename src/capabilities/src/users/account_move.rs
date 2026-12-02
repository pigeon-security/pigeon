//! The Directory side of an instance account move (docs/plans/instance-account-move.md): both
//! accounts' inventories, the record, the link and the ledger change in this one call, after
//! every pinned identity is checked again against what is stored now.

use serde_json::{Value, json};
use worker::Result;

use super::Directory;
use crate::{
    instances::{
        self,
        account_move::{self, Pinned},
        plan::{self, Ledger},
        record::Instance,
        sites_migration,
        tenancy::{self, Kind, Resource},
    },
    linked::{self, Link},
};

impl Directory {
    pub(super) fn move_instance(&self, args: &Value, time: i64) -> Result<Value> {
        let pinned: Pinned = serde_json::from_value(args["pinned"].clone())?;
        let person = args["person"].as_str().unwrap_or_default();
        let id = &pinned.request.instance;
        if person.is_empty()
            || !self.admins()?.iter().any(|admin| admin == person)
            || !self
                .owners(crate::membership::key(id))?
                .iter()
                .any(|owner| owner == person)
        {
            return Ok(json!(
                "An administrator who owns the instance must approve its move."
            ));
        }
        let record = |key: &str| -> Result<Option<Instance>> {
            self.setting_value(key, time)?
                .map(|raw| serde_json::from_str(&raw))
                .transpose()
                .map_err(Into::into)
        };
        let Some(prior) = record(&instances::key(id))? else {
            return Ok(json!("The instance record is missing."));
        };
        let Some(destination_record) = record(&instances::key(&pinned.request.destination))? else {
            return Ok(json!("The destination record is missing."));
        };
        let Some(link_raw) = self
            .setting_value(&linked::key(id), time)?
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(json!("The instance is not linked."));
        };
        let link: Link = serde_json::from_str(&link_raw)?;
        if pigeon_core::oauth::hash(&link_raw) != pinned.link_digest
            || link.account_id != pinned.from
            || link.instance != *id
        {
            return Ok(json!("The instance's link changed. Plan the move again."));
        }
        let destination_link: Option<Link> = self
            .setting_value(&linked::key(&destination_record.id), time)?
            .filter(|raw| !raw.is_empty())
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        if !destination_link.is_some_and(|link| {
            link.account_id == pinned.to
                && link.owned_by(person)
                && link.linked_ms == pinned.destination_linked_ms
        }) {
            return Ok(json!(
                "The destination link changed or is not the approver's."
            ));
        }
        for account in [&pinned.from, &pinned.to] {
            if self
                .setting_value(&linked::revoke_key(account), time)?
                .is_some_and(|lease| !lease.is_empty())
                || self
                    .setting_value(&tenancy::conversion::dedicated_key(account), time)?
                    .is_some()
            {
                return Ok(json!(
                    "An unlink or dedicated write is running in an account."
                ));
            }
        }
        let (Some(source), Some(destination)) = (
            self.linked_group(&pinned.from, time)?,
            self.linked_group(&pinned.to, time)?,
        ) else {
            return Ok(json!("Both accounts need their tenancy inventory."));
        };
        let Some(stage_raw) =
            self.setting_value(&sites_migration::stage_key(&pinned.request.stage), time)?
        else {
            return Ok(json!("The stage receipt is missing."));
        };
        let stage = match sites_migration::stage_facts(&stage_raw) {
            Ok(stage) => stage,
            Err(why) => return Ok(json!(why)),
        };
        let ledger_raw = self.setting_value(&plan::ledger_key(id), time)?;
        let ledger: Ledger = ledger_raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        if self
            .setting_value(&account_move::receipt_key(id), time)?
            .is_some()
        {
            return Ok(json!(
                "This instance has already moved once; its cleanup comes first."
            ));
        }
        let moved = match account_move::transition(
            &pinned,
            &prior,
            &ledger,
            &destination_record,
            &source,
            &destination,
            &stage,
            time,
        ) {
            Ok(moved) => moved,
            Err(why) => return Ok(json!(why)),
        };
        let kept = time.saturating_add(instances::KEPT_MS);
        self.setting_keep(
            &tenancy::key(&pinned.from),
            &tenancy::value(&moved.source)?,
            kept,
        )?;
        self.setting_keep(
            &tenancy::key(&pinned.to),
            &tenancy::value(&moved.destination)?,
            kept,
        )?;
        self.setting_keep(
            &account_move::archived_ledger_key(id, &pinned.from),
            ledger_raw.as_deref().unwrap_or("{}"),
            kept,
        )?;
        self.setting_keep(
            &plan::ledger_key(id),
            &serde_json::to_string(&moved.ledger)?,
            kept,
        )?;
        self.setting_keep(
            &instances::key(id),
            &serde_json::to_string(&moved.record)?,
            kept,
        )?;
        // The source link is kept only for reading the source account; the instance links the
        // destination afresh.
        self.setting_keep(
            &account_move::source_link_key(id),
            &link_raw,
            time.saturating_add(linked::KEPT_MS),
        )?;
        self.setting_keep(&linked::key(id), "", time.saturating_add(1))?;
        self.setting_keep(
            &account_move::receipt_key(id),
            &serde_json::to_string(&moved.receipt)?,
            kept,
        )?;
        Ok(json!(true))
    }

    /// Record in the moved instance's destination ledger a bucket or database its active,
    /// approved zone-move copy just created there, so its later plans own it.
    pub(super) fn zone_move_record(&self, args: &Value, time: i64) -> Result<Value> {
        let (Some(account), Some(instance), Some(token), Some(name)) = (
            args["account"].as_str(),
            args["instance"].as_str(),
            args["token"].as_str(),
            args["name"].as_str(),
        ) else {
            return Ok(json!(false));
        };
        let kind = match args["kind"].as_str() {
            Some("bucket") => Kind::Bucket,
            Some("database") => Kind::Database,
            _ => return Ok(json!(false)),
        };
        let Some(group) = self.linked_group(account, time)? else {
            return Ok(json!(false));
        };
        let resource = Resource {
            kind,
            id: name.into(),
        };
        if !group
            .active
            .as_ref()
            .is_some_and(|active| active.instance == instance && active.token == token)
            || !group.resident_owns(instance, &resource)
        {
            return Ok(json!(false));
        }
        let key = plan::ledger_key(instance);
        let mut ledger: Ledger = self
            .setting_value(&key, time)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .unwrap_or_default();
        let list = if kind == Kind::Bucket {
            &mut ledger.buckets
        } else {
            &mut ledger.databases
        };
        if !list.iter().any(|known| known == name) {
            list.push(name.into());
        }
        self.setting_keep(
            &key,
            &serde_json::to_string(&ledger)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }

    /// Hold a resident's account for one approved zone-move write (docs/plans/
    /// instance-account-move.md): only names already reserved for it, while no other apply is
    /// active. `cf.tenancy.finish` ends it.
    pub(super) fn begin_resident_write(&self, args: &Value, time: i64) -> Result<Value> {
        let (Some(account), Some(instance), Some(token)) = (
            args["account"].as_str(),
            args["instance"].as_str(),
            args["token"].as_str().filter(|token| !token.is_empty()),
        ) else {
            return Ok(json!(false));
        };
        let key = tenancy::key(account);
        let Some(mut group) = self.linked_group(account, time)? else {
            return Ok(json!("The destination inventory is missing."));
        };
        let names: Vec<Resource> = serde_json::from_value(args["resources"].clone())?;
        if group.active.is_some()
            || names.iter().any(|resource| {
                !matches!(resource.kind, Kind::Bucket | Kind::Database)
                    || !group.resident_owns(instance, resource)
            })
        {
            return Ok(json!(
                "The account is busy, or a name is not reserved for this moved instance."
            ));
        }
        group.active = Some(tenancy::Active {
            instance: instance.into(),
            token: token.into(),
        });
        self.setting_keep(
            &key,
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }
}
