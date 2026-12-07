//! The Data backup's B2 key, checked and stored in its owning account's Secrets Store
//! (docs/plans/backblaze-backup.md, docs/plans/shared-tenant-backup.md).
//!
//! A pasted `KEY_ID:APPLICATION_KEY` is checked with Backblaze's own authorization: the region
//! the record approves, and exactly the scope the Data Worker requires before every copy
//! (`pigeon_ingest::datastore::backup_key_scope`): the approved bucket alone, file reads and
//! writes, read-only inspection, and no deletion, retention change or governance bypass. It is
//! then written to the instance's `DATA_B2_{STORE}` slot (`{STORE}_B2_KEY` for a store with a
//! name of its own, `data_store::b2_slot`) and dropped. In a shared account the
//! slot is the instance's own claim ([`crate::instances::tenancy::require_secret`]). Nothing here
//! binds it; the approved Data plan does, and the Data Worker checks the key, the bucket's
//! privacy and its default Governance retention again before it copies anything.

use pigeon_core::s3;
use serde_json::{Value, json};
use worker::{Env, Method, Result};

use super::bad;
use super::probe::{self, Check, Status};
use crate::Context;
use crate::console::write::Write;
use crate::data_store::{self, Backup};
use crate::instances::{self, record::AccountRef, record::Instance};

/// The console write that checks and stores the backup's B2 key.
pub const SET_KEY: &str = "data-backup-key-set";
/// The console write that checks and stores the Data export bucket's B2 key
/// (docs/plans/data-export.md): the same checks, for `data.export`'s bucket, into its own slot.
pub const SET_EXPORT_KEY: &str = "data-export-key-set";

/// Which bucket's key a write sets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Which {
    Backup,
    Export,
}

impl Which {
    pub(super) fn of(action: &str) -> Self {
        if action == SET_EXPORT_KEY {
            Which::Export
        } else {
            Which::Backup
        }
    }

    fn slot(self, record: &Instance) -> String {
        match self {
            Which::Backup => data_store::b2_slot(record),
            Which::Export => data_store::export_slot(record),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Which::Backup => "pigeon Data backup key",
            Which::Export => "pigeon Data export key",
        }
    }
}

/// The approved instance a key is for: linked, with a Data store that names a backup (or, for
/// the export's key, an export). The export's bucket is checked as a backup's is.
async fn target(env: &Env, id: &str, which: Which) -> Result<(Instance, Backup)> {
    let record = instances::one(env, id)
        .await?
        .ok_or_else(|| bad("There is no approved instance."))?;
    if !matches!(record.account, AccountRef::Linked { .. }) {
        return Err(bad(
            "The backup key of a linked instance's Data store is set here; home's is set on Access.",
        ));
    }
    let dest = match which {
        Which::Backup => data_store::backup(&record)
            .cloned()
            .ok_or_else(|| bad("The approved record names no Data backup (data.backup)."))?,
        Which::Export => data_store::export(&record)
            .map(|e| Backup {
                bucket: e.bucket.clone(),
                endpoint: e.endpoint.clone(),
                region: e.region.clone(),
            })
            .ok_or_else(|| bad("The approved record names no Data export (data.export)."))?,
    };
    Ok((record, dest))
}

pub(super) async fn check_write(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let which = Which::of(w.action.id);
    let (record, backup) = target(cx.env, w.text(), which).await?;
    Ok(json!({
        "instance": record.id, "bucket": backup.bucket, "slot": which.slot(&record),
    }))
}

/// Backblaze's answer to `b2_authorize_account` (`status`, `body`) read for `backup`: whether it
/// authorized, in the approved region, with exactly the backup writer's scope. Pure, so the
/// smoke suite feeds it recorded answers; the key is never in it.
pub fn key_checks(status: u16, body: &str, backup: &Backup) -> Vec<Check> {
    const LABEL: &str = "b2_authorize_account";
    if status != 200 {
        let (error, message) = probe::json_error(body);
        return vec![
            Check::new(
                "authorize",
                LABEL,
                Status::Fail,
                "Backblaze did not accept the key: check that the key ID and application key \
                 are pasted whole and that the key has not been deleted.",
            )
            .code(probe::code(
                status,
                error.as_deref(),
                message.as_deref(),
                &[],
            )),
            probe::skipped("scope", "Key scope", "Backblaze did not authorize the key."),
        ];
    }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let storage = &v["apiInfo"]["storageApi"];
    let region = storage["s3ApiUrl"].as_str() == Some(backup.endpoint.as_str());
    let scoped = pigeon_ingest::datastore::backup_key_scope(&storage["allowed"], &backup.bucket);
    let capabilities = storage["allowed"]["capabilities"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    vec![
        if region {
            Check::new(
                "authorize",
                LABEL,
                Status::Ok,
                format!("Authorized at {}.", backup.endpoint),
            )
        } else {
            Check::new(
                "authorize",
                LABEL,
                Status::Fail,
                format!(
                    "The key is not for the approved backup endpoint {}.",
                    backup.endpoint
                ),
            )
        }
        .code(probe::quote(
            storage["s3ApiUrl"].as_str().unwrap_or("no s3ApiUrl"),
        )),
        if scoped {
            Check::new(
                "scope",
                "Key scope",
                Status::Ok,
                format!(
                    "Limited to {} with backup permissions only: no deletion, retention change \
                     or governance bypass.",
                    backup.bucket
                ),
            )
        } else {
            Check::new(
                "scope",
                "Key scope",
                Status::Fail,
                format!(
                    "Make a key restricted to bucket {} with exactly listBuckets, listFiles, \
                     readBuckets, readFiles, writeFiles, readBucketRetentions and \
                     readFileRetentions.",
                    backup.bucket
                ),
            )
        }
        .code(probe::quote(&capabilities)),
    ]
}

/// The checks of a pasted backup key for `record`: its format, Backblaze's answer
/// ([`key_checks`]) and where it will be kept. Stores nothing; the key is used and dropped.
async fn checks(
    env: &Env,
    record: &Instance,
    backup: &Backup,
    which: Which,
    pair: &str,
) -> Result<(Vec<Check>, Option<s3::Keys>)> {
    let (format, keys) = probe::pair(pair, 1024);
    let mut checks = vec![format];
    let Some(keys) = keys else {
        return Ok((checks, None));
    };
    let basic = pigeon_core::git::base64(
        format!("{}:{}", keys.access_key_id, keys.secret_access_key).as_bytes(),
    );
    match super::net::http(
        Method::Get,
        probe::B2_AUTHORIZE,
        &[("authorization", format!("Basic {basic}"))],
        None,
    )
    .await
    {
        Ok((status, body)) => checks.extend(key_checks(status, &body, backup)),
        Err(_) => checks.push(probe::unreachable(
            "authorize",
            "b2_authorize_account",
            "Backblaze",
        )),
    }
    let slot = which.slot(record);
    let owned = crate::instances::tenancy::require_secret(env, record, &slot).await;
    checks.push(probe::linked_slot(&slot, owned));
    Ok((checks, Some(keys)))
}

/// `write_probe` of `data-backup-key-set`: [`checks`] as a card's checks.
pub(super) async fn probe_write(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let which = Which::of(w.action.id);
    let (record, backup) = match target(cx.env, w.text(), which).await {
        Ok(found) => found,
        Err(e) => {
            return Ok(probe::answer(vec![Check::new(
                "instance",
                "Instance",
                Status::Fail,
                e.to_string(),
            )]));
        }
    };
    let pair = w.change["value"].as_str().unwrap_or_default();
    Ok(probe::answer(
        checks(cx.env, &record, &backup, which, pair).await?.0,
    ))
}

/// The same checks as [`probe_write`], refused at the first failure; then the key is stored in
/// the instance's `DATA_B2_{STORE}` slot (`{STORE}_B2_KEY` for a store with a name of its own)
/// of its owning account's Secrets Store.
pub(super) async fn save(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let which = Which::of(w.action.id);
    let (record, backup) = target(cx.env, w.text(), which).await?;
    let pair = crate::arg(&w.change, "value")?;
    let (checks, keys) = checks(cx.env, &record, &backup, which, pair).await?;
    probe::refuse(&checks)?;
    keys.ok_or_else(|| bad("The key is not KEY_ID:APPLICATION_KEY."))?;
    let slot = which.slot(&record);
    crate::instances::tenancy::require_secret(cx.env, &record, &slot).await?;
    let host = cx.env.var("PLATFORM_HOST")?.to_string();
    let mut account =
        crate::linked::account_for_capability(cx.env, &host, &record.id, "secrets").await?;
    if crate::instances::tenancy::linked_id(&record) != Some(account.id.as_str()) {
        return Err(bad(
            "The linked account differs from the instance's account.",
        ));
    }
    account.secrets_store = crate::secrets::linked_store(&account)
        .await?
        .ok_or_else(|| bad("Create a Secrets Store in the linked account first."))?;
    instances::tenancy::secret_write::put(
        cx.env,
        &record,
        &account,
        &slot,
        pair.trim(),
        &format!("{}: {}", which.label(), backup.bucket),
    )
    .await?;
    Ok(json!({
        "instance": record.id, "bucket": backup.bucket, "slot": slot, "verified": true,
        "next": "Review and apply the instance plan: it binds the slot, and the Data Worker \
                 checks the key, the bucket's privacy and its Governance retention before \
                 each copy.",
    }))
}
