//! Directory checks for source and compute writes outside instance applies.

use pigeon_core::oauth::hash;
use serde_json::{Value, json};
use worker::Result;

use super::Directory;
use crate::{
    instances::{self, record::Instance, tenancy},
    linked::{self, Link},
};

fn marker_key(account: &str, store: &str, slot: &str) -> String {
    format!(
        "cf-secret-create:{}",
        hash(&json!([account, store, slot]).to_string())
    )
}

impl Directory {
    pub(super) fn begin_tenancy_secret(&self, args: &Value, time: i64) -> Result<Value> {
        let value = |key: &str| args[key].as_str().unwrap_or_default();
        let instance = value("instance");
        let account = value("account");
        let Some(record) = self.setting_value(&instances::key(instance), time)? else {
            return Ok(json!(false));
        };
        let record: Instance = serde_json::from_str(&record)?;
        let Some(link) = self
            .setting_value(&linked::key(instance), time)?
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(json!(false));
        };
        let link: Link = serde_json::from_str(&link)?;
        if record.id != instance
            || link.instance != instance
            || link.account_id != account
            || args["linked_ms"].as_i64() != Some(link.linked_ms)
            || args["version"].as_u64() != Some(record.version)
        {
            return Ok(json!(
                "The approved record or link changed. Review the credential again."
            ));
        }
        let Some(mut group) = self.linked_group(account, time)? else {
            return Ok(json!(false));
        };
        let (strict, previous) = match group.begin_secret_write(
            &record,
            value("store"),
            value("slot"),
            value("token"),
        ) {
            Ok(entry) => entry,
            Err(reason) => return Ok(json!(reason)),
        };
        // Persist the random identity before writing the provider so a retry can identify a
        // create whose response or Directory update was interrupted, without adopting by name.
        let until = time.saturating_add(instances::KEPT_MS);
        let marker = if strict && previous.is_none() {
            let key = marker_key(account, value("store"), value("slot"));
            if let Some(saved) = self.setting_value(&key, time)? {
                saved
            } else {
                let marker = value("marker");
                if marker.is_empty() {
                    return Ok(json!(false));
                }
                self.setting_keep(&key, marker, until)?;
                marker.into()
            }
        } else {
            String::new()
        };
        self.setting_keep(&tenancy::key(account), &tenancy::value(&group)?, until)?;
        Ok(json!({"strict":strict, "previous":previous, "marker":marker}))
    }

    pub(super) fn record_tenancy_secret(&self, args: &Value, time: i64) -> Result<Value> {
        let value = |key: &str| args[key].as_str().unwrap_or_default();
        let account = value("account");
        let Some(mut group) = self.linked_group(account, time)? else {
            return Ok(json!(false));
        };
        if group.store_id() != Some(value("store"))
            || !group.record_secret_write(
                value("instance"),
                value("token"),
                value("slot"),
                value("provider_id"),
            )
        {
            return Ok(json!(false));
        }
        self.setting_keep(
            &tenancy::key(account),
            &tenancy::value(&group)?,
            time.saturating_add(instances::KEPT_MS),
        )?;
        let key = marker_key(account, value("store"), value("slot"));
        if self.setting_value(&key, time)?.is_some() {
            self.setting_keep(&key, "", time.saturating_sub(1))?;
        }
        Ok(json!(true))
    }
}
