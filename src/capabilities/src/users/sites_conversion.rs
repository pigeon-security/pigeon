use serde_json::{Value, json};
use worker::Result;

use super::Directory;
use crate::{
    instances::{
        self, plan,
        record::Instance,
        tenancy::{
            self,
            conversion::{self, ReviewTarget, Target},
            zone,
        },
    },
    linked::{self, AccountUse, Link},
};

impl Directory {
    pub(super) fn convert_sites(&self, args: &Value, time: i64) -> Result<Value> {
        let target: Target = serde_json::from_value(args["target"].clone())?;
        let person = args["person"].as_str().unwrap_or_default();
        if !self.admins()?.iter().any(|admin| admin == person) {
            return Ok(json!(false));
        }
        let Some(record) = self.setting_value(&instances::key(&target.instance), time)? else {
            return Ok(json!(false));
        };
        let record: Instance = serde_json::from_str(&record)?;
        let Some(link) = self
            .setting_value(&linked::key(&target.instance), time)?
            .filter(|link| !link.is_empty())
        else {
            return Ok(json!(false));
        };
        let link: Link = serde_json::from_str(&link)?;
        let Some(ledger) = self.setting_value(&plan::ledger_key(&target.instance), time)? else {
            return Ok(json!(false));
        };
        if !conversion::verify_target(&target, person, &record, &link, &ledger, &args["inventory"])
        {
            return Ok(json!(
                "The record, OAuth link, or resource ledger changed. Review again."
            ));
        }
        if self.linked_account_usage(&target.instance, &target.account, time)?
            != AccountUse::Dedicated
            || self
                .setting_value(&linked::revoke_key(&target.account), time)?
                .is_some()
            || self
                .setting_value(&conversion::dedicated_key(&target.account), time)?
                .is_some()
        {
            return Ok(json!(
                "An account write or conflicting ownership was detected. Review again."
            ));
        }
        let group = conversion::keep(&record, &ledger, &args["inventory"], &target, time)?;
        self.setting_keep(
            &tenancy::key(&target.account),
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }

    pub(super) fn rereview_sites(&self, args: &Value, time: i64) -> Result<Value> {
        let target: ReviewTarget = serde_json::from_value(args["target"].clone())?;
        let ownership = &target.ownership;
        let person = args["person"].as_str().unwrap_or_default();
        if !self.admins()?.iter().any(|admin| admin == person)
            && !self
                .owners(crate::membership::key(&ownership.instance))?
                .iter()
                .any(|owner| owner == person)
        {
            return Ok(json!(
                "An instance owner must approve the incumbent re-review."
            ));
        }
        let Some(record) = self.setting_value(&instances::key(&ownership.instance), time)? else {
            return Ok(json!(false));
        };
        let record: Instance = serde_json::from_str(&record)?;
        let Some(link) = self
            .setting_value(&linked::key(&ownership.instance), time)?
            .filter(|link| !link.is_empty())
        else {
            return Ok(json!(false));
        };
        let link: Link = serde_json::from_str(&link)?;
        let Some(ledger) = self.setting_value(&plan::ledger_key(&ownership.instance), time)? else {
            return Ok(json!(false));
        };
        if !conversion::verify_target(
            ownership,
            person,
            &record,
            &link,
            &ledger,
            &args["inventory"],
        ) || self
            .setting_value(&linked::revoke_key(&ownership.account), time)?
            .is_some()
        {
            return Ok(json!(
                "The record, OAuth link or resource ledger changed. Review again."
            ));
        }
        let Some(group) = self.linked_group(&ownership.account, time)? else {
            return Ok(json!(false));
        };
        let group = conversion::keep_review(group, &record, &args["inventory"], &target, time)?;
        self.setting_keep(
            &tenancy::key(&ownership.account),
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }

    pub(super) fn own_tenant_zone(&self, args: &Value, time: i64) -> Result<Value> {
        let target: zone::Target = serde_json::from_value(args["target"].clone())?;
        let person = args["person"].as_str().unwrap_or_default();
        if !target.valid() || !self.admins()?.iter().any(|admin| admin == person) {
            return Ok(json!(false));
        }
        let Some(record) = self.setting_value(&instances::key(&target.instance), time)? else {
            return Ok(json!(false));
        };
        let record: Instance = serde_json::from_str(&record)?;
        let Some(link) = self
            .setting_value(&linked::key(&target.instance), time)?
            .filter(|link| !link.is_empty())
        else {
            return Ok(json!(false));
        };
        let link: Link = serde_json::from_str(&link)?;
        if !target.matches(person, &record, &link)
            || self
                .setting_value(&linked::revoke_key(&target.account), time)?
                .is_some()
        {
            return Ok(json!("The record or OAuth link changed. Review again."));
        }
        let Some(mut group) = self.linked_group(&target.account, time)? else {
            return Ok(json!(false));
        };
        if let Err(reason) =
            group.reserve_tenant_zone(&record, &target.zone, &target.zone_id, target.revision)
        {
            return Ok(json!(reason));
        }
        self.setting_keep(
            &tenancy::key(&target.account),
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }

    pub(super) fn dedicated_sites_write(
        &self,
        begin: bool,
        args: &Value,
        time: i64,
    ) -> Result<Value> {
        let account = args["account"].as_str().unwrap_or_default();
        let instance = args["instance"].as_str().unwrap_or_default();
        let token = args["token"].as_str().unwrap_or_default();
        if account.is_empty() || instance.is_empty() || token.is_empty() {
            return Ok(json!(false));
        }
        let key = conversion::dedicated_key(account);
        let previous = self.setting_value(&key, time)?;
        if begin {
            if previous.is_some()
                || self.linked_group(account, time)?.is_some()
                || self
                    .setting_value(&linked::revoke_key(account), time)?
                    .is_some()
            {
                return Ok(json!(
                    "The dedicated account is busy or its ownership changed."
                ));
            }
            if let Some(version) = args["version"].as_u64() {
                let record: Option<Instance> = self
                    .setting_value(&instances::key(instance), time)?
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()?;
                if record.is_none_or(|record| record.id != instance || record.version != version) {
                    return Ok(json!("The instance changed before applying."));
                }
            }
            self.setting_keep(&key, token, time.saturating_add(60 * 60 * 1_000))?;
        } else {
            if previous.as_deref() != Some(token) {
                return Ok(json!(false));
            }
            self.setting_keep(&key, "", time.saturating_sub(1))?;
        }
        Ok(json!(true))
    }
}
