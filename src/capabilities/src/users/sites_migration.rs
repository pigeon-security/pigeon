use serde_json::{Value, json};
use worker::Result;

use super::Directory;
use crate::{
    instances::{
        self, data_ingest_runtime,
        plan::{self, Ledger},
        record::Instance,
        sites_migration::{Identity, Request, resources},
        tenancy::{self, Group},
    },
    linked::{self, AccountUse, Link},
};

impl Directory {
    pub(super) fn reserve_sites_stage(&self, args: &Value, time: i64) -> Result<Value> {
        let source: Identity = serde_json::from_value(args["source"].clone())?;
        let destination: Identity = serde_json::from_value(args["destination"].clone())?;
        let request: Request = serde_json::from_value(args["request"].clone())?;
        let runtime: Option<data_ingest_runtime::Ownership> =
            serde_json::from_value(args["destination_runtime"].clone())?;
        let Some(token) = args["token"].as_str() else {
            return Ok(json!(false));
        };
        let Some(revision) = args["revision"].as_u64() else {
            return Ok(json!(false));
        };
        if request.source != source.instance
            || request.destination != destination.instance
            || source.account == destination.account
        {
            return Ok(json!("The staged account identities do not match."));
        }
        let Some(source_record) = self.current_stage_record(&source, time)? else {
            return Ok(json!("The source record or link changed."));
        };
        let Some(destination_record) = self.current_stage_record(&destination, time)? else {
            return Ok(json!("The destination record or link changed."));
        };
        if source_record.shared_sites || destination_record.shared_sites {
            return Ok(json!(
                "The stage requires a dedicated source and destination incumbent."
            ));
        }
        if let Some(source_group) = self.linked_group(&source.account, time)?
            && !source_group.accepts_incumbent_sibling(&source_record)
        {
            return Ok(json!(
                "The source account has different approved ownership."
            ));
        }
        let key = tenancy::key(&destination.account);
        let mut group: Group = if let Some(raw) = self.setting_value(&key, time)? {
            serde_json::from_str(&raw)?
        } else {
            if revision != 0
                || self
                    .setting_value(
                        &tenancy::conversion::dedicated_key(&destination.account),
                        time,
                    )?
                    .is_some()
                || self.linked_account_usage(&destination.instance, &destination.account, time)?
                    != AccountUse::Dedicated
                || self
                    .setting_value(&linked::revoke_key(&destination.account), time)?
                    .is_some()
            {
                return Ok(json!(
                    "Current destination account ownership could not be confirmed."
                ));
            }
            let Some(raw) = self.setting_value(&plan::ledger_key(&destination.instance), time)?
            else {
                return Ok(json!(
                    "The incumbent needs an existing provisioning ledger."
                ));
            };
            let ledger: Ledger = serde_json::from_str(&raw)?;
            match Group::with_incumbent(&destination_record, &ledger, runtime.clone()) {
                Ok(group) => group,
                Err(reason) => return Ok(json!(reason)),
            }
        };
        if group.account_id != destination.account {
            return Ok(json!("The destination account inventory does not match."));
        }
        if group
            .incumbent
            .as_ref()
            .and_then(|owner| owner.runtime.as_ref())
            != runtime.as_ref()
        {
            return Ok(json!(
                "The destination Container identity changed since review."
            ));
        }
        if let Err(reason) = group.prepare(&destination_record, &[]) {
            return Ok(json!(reason));
        }
        if let Err(reason) = group.reserve_stage(
            &destination.instance,
            &source.instance,
            &resources(&request),
            revision,
            token,
        ) {
            return Ok(json!(reason));
        }
        self.setting_keep(
            &key,
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        Ok(json!(true))
    }

    fn current_stage_record(&self, identity: &Identity, time: i64) -> Result<Option<Instance>> {
        let record: Option<Instance> = self
            .setting_value(&instances::key(&identity.instance), time)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        let link: Option<Link> = self
            .setting_value(&linked::key(&identity.instance), time)?
            .filter(|raw| !raw.is_empty())
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        Ok(record.filter(|record| {
            record.version == identity.version
                && record.id == identity.instance
                && tenancy::linked_id(record) == Some(&identity.account)
                && link.is_some_and(|link| {
                    link.account_id == identity.account && link.linked_ms == identity.linked_ms
                })
        }))
    }
}
