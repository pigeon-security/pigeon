//! Enabling the managed destination's multipart publisher (docs/plans/multipart-enable.md):
//! the manual key's console write, and the canary check.
//!
//! The key a person pastes is checked against the instance's own Data bucket, written to its
//! linked Secrets Store slot and dropped: only its fingerprint is answered, for the record
//! change the console proposes next. Nothing here binds it; the approved Data plan does.

use pigeon_core::{r2, s3};
use pigeon_ingest::managed_destination as wire;
use serde_json::{Value, json};
use worker::{Env, Result};

use super::{bad, net, now_ms};
use crate::console::write::Write;
use crate::instances::{self, data_publisher, record::AccountRef, record::Instance};
use crate::{Context, data_store};

/// The canary check tool.
pub const CHECK: &str = "data_ingest_multipart_check";
/// The console write that checks and stores a manual R2 key.
pub const SET_KEY: &str = "data-multipart-key-set";

/// Why large-file uploads are not offered for `record`: they need a linked instance whose
/// Data store runs in its own Worker.
const UNAVAILABLE: &str =
    "Large-file uploads need a linked instance whose Data store runs in its own Worker.";

/// The Directory key holding the fingerprint of the large-file key last saved for instance
/// `id`: not a secret (the record holds it once bound), kept so `data`'s drawer writes it when
/// the person chooses "I provide a key", with no fingerprint to type.
fn saved_key(id: &str) -> String {
    format!("data_multipart_key:{id}")
}

/// How long a saved fingerprint is kept for the record change that binds it.
const SAVED_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// The fingerprint of the large-file key last saved for `id`, if it is still kept.
async fn saved_fingerprint(env: &Env, id: &str) -> Option<String> {
    crate::users::directory(env, "setting.get", json!({ "key": saved_key(id) }))
        .await
        .ok()?
        .as_str()
        .filter(|f| pigeon_ingest::managed_destination::digest(f))
        .map(str::to_string)
}

fn available(record: &Instance) -> bool {
    data_store::enabled(record)
        && !data_store::inline(record)
        && matches!(record.account, AccountRef::Linked { .. })
}

/// The approved instance a multipart write or check is for: linked, with a standalone Data
/// Worker.
async fn target(env: &Env, id: &str) -> Result<Instance> {
    let record = instances::one(env, id)
        .await?
        .ok_or_else(|| bad("There is no approved instance."))?;
    if !available(&record) {
        return Err(bad(UNAVAILABLE));
    }
    Ok(record)
}

/// `data_ingest_multipart_check {instance}`: the Data Worker's canary, answered as it ran, with
/// `state` (`verified`, `failed`) and `saved_fingerprint`, the fingerprint of the key last
/// saved, which `data`'s drawer writes as `multipart_publisher`. A key saved but not yet bound
/// (the canary cannot run) answers `state: saved` with no `passed`. An instance large-file
/// uploads are not offered for answers `available: false` and no `state`, so `data`'s drawer
/// does not show the large-file key there.
pub(super) async fn check(env: &Env, instance: &str) -> Result<Value> {
    let record = instances::one(env, instance)
        .await?
        .ok_or_else(|| bad("There is no approved instance."))?;
    if !available(&record) {
        return Ok(json!({ "instance": record.id, "available": false, "note": UNAVAILABLE }));
    }
    let saved = saved_fingerprint(env, &record.id).await;
    let bound = data_publisher::fingerprint(&record).map(str::to_string);
    let pending = |why: &str| -> Result<Value> {
        match &saved {
            // Saved, not yet bound: the record change that binds it comes next.
            Some(fingerprint) if bound.as_ref() != Some(fingerprint) => Ok(json!({
                "instance": record.id,
                "available": true,
                "state": "saved",
                "saved_fingerprint": fingerprint,
                "note": "Saved. Approve the record change that binds its fingerprint; the Data \
                         plan then binds it, and this check runs the canary.",
            })),
            _ => Err(bad(why)),
        }
    };
    let (origin, key) = match data_store::reach(env, &record).await {
        Ok(reached) => reached,
        Err(e) => return pending(&e.to_string()),
    };
    if !wire::valid_origin(&origin) {
        return Err(bad("The Data Worker has no approved HTTPS origin."));
    }
    let Ok(reply) = net::data_post(&origin, wire::CANARY_PATH, &key, now_ms(), &json!({})).await
    else {
        return pending(
            "The Data Worker could not run the canary: bind the multipart publisher with an \
             approved Data plan first (the Data Worker must be the current build).",
        );
    };
    let canary: Value = serde_json::from_str(&reply)?;
    let passed = canary["passed"].as_bool() == Some(true);
    // A newer key than the one bound is still to bind: it stands as saved.
    let state = match (&saved, passed) {
        (Some(f), _) if bound.as_ref() != Some(f) => "saved",
        (_, true) => "verified",
        (_, false) => "failed",
    };
    Ok(json!({
        "instance": record.id,
        "available": true,
        "passed": passed,
        "state": state,
        "saved_fingerprint": saved.or(bound),
        "canary": canary,
        "note": if passed {
            "Large-file uploads are ready: ingest plans now write objects over 16 MiB."
        } else {
            "The canary failed: ingest keeps skipping objects over 16 MiB. See `checks`."
        },
    }))
}

pub(super) async fn check_write(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = target(cx.env, w.text()).await?;
    Ok(json!({ "instance": record.id, "bucket": data_store::store_name(&record) }))
}

/// Checks the pasted key (`ACCESS_KEY_ID:SECRET`) against the Data bucket only, writes its
/// credential to the instance's publisher slot, and answers the fingerprint to propose.
pub(super) async fn save(cx: &Context<'_>, host: &str, w: &Write<'_>) -> Result<Value> {
    let record = target(cx.env, w.text()).await?;
    let pair = super::arg(&w.change, "value")?;
    if pair.len() > 512 || pair.chars().any(char::is_control) {
        return Err(bad("Supply the key as ACCESS_KEY_ID:SECRET_ACCESS_KEY."));
    }
    let keys = s3::parse_keys(pair)?;
    let account =
        crate::linked::account_for_capability(cx.env, host, &record.id, "secrets").await?;
    if !matches!(&record.account, AccountRef::Linked { account_id }
        if account_id.as_deref() == Some(account.id.as_str()))
    {
        return Err(bad(
            "The linked account does not match the approved instance.",
        ));
    }
    let bucket = data_store::store_name(&record);
    r2::require_private_bucket(
        &account,
        &r2::Bucket {
            name: bucket.clone(),
            jurisdiction: None,
        },
    )
    .await
    .map_err(|_| bad("Could not verify the instance's Data bucket is private."))?;
    let store = crate::secrets::linked_store(&account)
        .await?
        .ok_or_else(|| {
            bad("Set up the linked instance's Secrets Store first (its plan creates one).")
        })?;
    data_publisher::verify_key(&account.id, &bucket, &keys).await?;
    let (text, fingerprint) = data_publisher::credential(&account.id, &bucket, &keys);
    let slot = data_publisher::slot_for(&record.id, &fingerprint);
    data_publisher::write_slot(&account, &store, &slot, &text).await?;
    // Kept for the record change that binds it: `data`'s drawer writes it for "I provide a key".
    crate::users::directory(
        cx.env,
        "setting.put",
        json!({ "key": saved_key(&record.id), "value": fingerprint, "ttl_ms": SAVED_TTL_MS }),
    )
    .await?;
    let next = format!(
        "Saved. Approve the record change that binds it: Data's options write \
         data.multipart_publisher = {fingerprint} for \u{201c}I provide a key\u{201d}. The Data \
         plan then binds it, and data_ingest_multipart_check verifies it."
    );
    Ok(json!({
        "instance": record.id,
        "bucket": bucket,
        "slot": slot,
        "fingerprint": fingerprint,
        "verified": true,
        "next": next,
    }))
}
