//! Reviewed cross-account staging for an existing published Site.

use pigeon_core::{
    Account,
    r2::{self, Bucket},
    site_publish::{self, Owner},
    workers,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Error, Result};

mod browser;
pub use browser::{BROWSER_PATH, render as render_preview, serve};

use super::{
    Context, data_ingest_runtime, one,
    sites_migration_release::{self as releases, MigrationStore, StoreMode},
    take, tenancy,
};
use crate::{
    linked,
    users::{directory, person_of},
};

pub const PLAN: &str = "site_migration_plan";
pub const APPLY: &str = "site_migration_stage";
const PREVIEW_TTL_MS: f64 = 60. * 60. * 1000.;
const INTENT: &str = "sites_account_stage_v1";

fn bad(reason: &str) -> Error {
    Error::RustError(reason.into())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub source: String,
    pub destination: String,
    /// A new, unused private bucket in the destination account.
    pub bucket: String,
    /// A new, unused Worker in the destination account.
    pub worker: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub instance: String,
    pub account: String,
    pub version: u64,
    pub linked_ms: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub request: Request,
    pub source: Identity,
    pub destination: Identity,
    pub revision: u64,
    pub site: String,
    pub base_url: String,
    pub source_bucket: Bucket,
    pub snapshot: super::sites_migration_release::Snapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_runtime: Option<data_ingest_runtime::Ownership>,
}

pub fn is_stage(payload: &Value) -> bool {
    payload["intent"] == INTENT
}

fn validate(request: &Request) -> Result<()> {
    let instance_id = |id: &str| {
        id.len() <= 64
            && id.matches('/').count() <= 1
            && id.split('/').all(site_publish::valid_mount_segment)
    };
    if request.source == request.destination
        || !instance_id(&request.source)
        || !instance_id(&request.destination)
    {
        return Err(bad("Choose two distinct linked instances."));
    }
    if !(3..=63).contains(&request.bucket.len())
        || !site_publish::valid_mount_segment(&request.bucket)
        || !site_publish::valid_mount_segment(&request.worker)
    {
        return Err(bad("Choose a new destination bucket and Worker name."));
    }
    Ok(())
}

async fn linked_identity(
    cx: &Context<'_>,
    host: &str,
    record: &super::record::Instance,
    owner: Option<&crate::users::User>,
) -> Result<(Identity, Account)> {
    let account = tenancy::linked_id(record)
        .filter(|account| *account != cx.account.id)
        .ok_or_else(|| bad("Both records must name exact non-platform linked accounts."))?;
    let saved = linked::link(cx.env, &record.id)
        .await?
        .filter(|link| link.account_id == account)
        .ok_or_else(|| bad("The approved Cloudflare account and saved link do not match."))?;
    if owner.is_some() && saved.linked_by_id.is_none() {
        return Err(bad(
            "Re-link the destination to record its authenticated owner before requesting a stage.",
        ));
    }
    if owner.is_some_and(|owner| !saved.owned_by(&owner.id)) {
        return Err(bad(
            "The approving administrator must own the destination OAuth link.",
        ));
    }
    let provider = linked::account_for_bound(cx.env, host, &record.id, account).await?;
    Ok((
        Identity {
            instance: record.id.clone(),
            account: account.to_string(),
            version: record.version,
            linked_ms: saved.linked_ms,
        },
        provider,
    ))
}

fn source_owner(review: &Review) -> Owner<'_> {
    Owner {
        instance: &review.source.instance,
        site: &review.site,
        base_url: &review.base_url,
    }
}

pub fn resources(request: &Request) -> [tenancy::Resource; 2] {
    [
        tenancy::Resource {
            kind: tenancy::Kind::Worker,
            id: request.worker.clone(),
        },
        tenancy::Resource {
            kind: tenancy::Kind::Bucket,
            id: request.bucket.clone(),
        },
    ]
}

fn destination_bucket(request: &Request) -> Bucket {
    Bucket {
        name: request.bucket.clone(),
        jurisdiction: None,
    }
}

fn site(source: &super::record::Instance, platform_zone: &str) -> Result<(String, String, Bucket)> {
    let source = serde_json::to_value(source)?;
    let selected = site_publish::site(&source).map_err(|reason| bad(&reason))?;
    if site_publish::protected(&source, selected) {
        return Err(bad(
            "Cross-account staging currently supports public published Sites only.",
        ));
    }
    let name = selected["name"]
        .as_str()
        .ok_or_else(|| bad("The publishing profile does not name a site."))?;
    let base_url = site_publish::base_url(selected, platform_zone)
        .ok_or_else(|| bad("The publishing profile has no canonical base URL."))?;
    let bucket = selected["bucket"]
        .as_str()
        .ok_or_else(|| bad("The publishing profile does not name a bucket."))?;
    Ok((
        name.into(),
        base_url,
        Bucket {
            name: bucket.into(),
            jurisdiction: selected["jurisdiction"].as_str().map(str::to_string),
        },
    ))
}

async fn reviewed(
    cx: &Context<'_>,
    host: &str,
    platform_zone: &str,
    request: Request,
    staging: bool,
) -> Result<(Review, Account, Account)> {
    validate(&request)?;
    let source_record = one(cx.env, &request.source)
        .await?
        .ok_or_else(|| bad("The source instance is unknown."))?;
    let destination_record = one(cx.env, &request.destination)
        .await?
        .ok_or_else(|| bad("The destination instance is unknown."))?;
    if source_record.shared_sites || destination_record.shared_sites {
        return Err(bad(
            "Staging requires a dedicated source and an incumbent destination.",
        ));
    }
    let (source, from) = linked_identity(cx, host, &source_record, None).await?;
    let (destination, to) = linked_identity(
        cx,
        host,
        &destination_record,
        cx.caller.and_then(person_of).filter(|_| staging),
    )
    .await?;
    if source.account == destination.account {
        return Err(bad("Choose two distinct Cloudflare accounts."));
    }
    if let Some(group) = tenancy::group(cx.env, &source.account).await?
        && group.prepare(&source_record, &[]).is_err()
    {
        return Err(bad("The source account has different approved ownership."));
    }
    if staging {
        let link = linked::link(cx.env, &destination.instance)
            .await?
            .ok_or_else(|| bad("The destination link is unavailable."))?;
        if let Some(why) = linked::capability_refusal(
            &destination.instance,
            tenancy::MEMBERSHIP_SCOPE,
            link.scope.as_deref(),
        ) {
            return Err(bad(&why));
        }
        let bearer = to
            .bearer
            .as_deref()
            .ok_or_else(|| bad("The destination link closed."))?;
        let memberships = pigeon_core::cloudflare::call(
            bearer,
            worker::Method::Get,
            "/memberships?status=accepted&per_page=50",
            None,
        )
        .await
        .map_err(|_| bad("The destination administrator membership could not be verified. Check Memberships Read."))?;
        if !tenancy::provider_admin(&memberships, &destination.account) {
            return Err(bad(
                "Cloudflare did not confirm administrator membership in the destination account.",
            ));
        }
    }
    let (site, base_url, source_bucket) = site(&source_record, platform_zone)?;
    let owner = Owner {
        instance: &source.instance,
        site: &site,
        base_url: &base_url,
    };
    let source_store = MigrationStore::new(&from, &source_bucket, StoreMode::ReadOnly)?;
    let snapshot = releases::snapshot(&source_store, &owner)
        .await
        .map_err(|error| {
            bad(&format!(
                "Could not review the source R2 release inventory: {error}"
            ))
        })?;
    let destination_runtime =
        if let Some(runtime) = data_ingest_runtime::configured(&destination_record) {
            let bearer = to
                .bearer
                .as_deref()
                .ok_or_else(|| bad("The destination link closed."))?;
            let worker = crate::data_store::store_name(&destination_record);
            Some(
                data_ingest_runtime::observe_owned(bearer, &destination.account, &worker, runtime)
                    .await
                    .map_err(|error| {
                        bad(&format!(
                            "Could not verify the destination Container runtime: {error}"
                        ))
                    })?,
            )
        } else {
            None
        };
    let mut group = match tenancy::group(cx.env, &destination.account).await? {
        Some(group) => group,
        None => tenancy::Group::with_incumbent(
            &destination_record,
            &super::ledger(cx.env, &destination_record.id).await?,
            destination_runtime.clone(),
        )
        .map_err(|reason| bad(&reason))?,
    };
    if group
        .incumbent
        .as_ref()
        .and_then(|owner| owner.runtime.as_ref())
        != destination_runtime.as_ref()
    {
        return Err(bad(
            "The destination Container identity changed since it was reserved.",
        ));
    }
    group
        .prepare(&destination_record, &[])
        .map_err(|reason| bad(&reason))?;
    let revision = group.revision;
    group
        .reserve_stage(
            &destination.instance,
            &source.instance,
            &resources(&request),
            revision,
            "preview",
        )
        .map_err(|reason| bad(&reason))?;
    if r2::bucket_exists(&to, &destination_bucket(&request)).await?
        || workers::exists(&to, &request.worker).await?
    {
        return Err(bad(
            "The reviewed destination bucket and Worker names must be unused.",
        ));
    }
    Ok((
        Review {
            request,
            source,
            destination,
            revision,
            site,
            base_url,
            source_bucket,
            snapshot,
            destination_runtime,
        },
        from,
        to,
    ))
}

fn digest(review: &Review) -> Result<String> {
    Ok(pigeon_core::oauth::hash(&serde_json::to_string(&(
        INTENT,
        review,
        super::plan::COMPATIBILITY_DATE,
        BROWSER_PATH,
        pigeon_core::oauth::hash(super::sites_migration_release::PREVIEW_MODULE),
    ))?))
}

pub async fn plan(
    cx: &Context<'_>,
    host: &str,
    platform_zone: &str,
    args: &Value,
) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("A known caller is required."))?;
    let person = person_of(caller).ok_or_else(|| bad("The caller needs an approving person."))?;
    crate::users::require_admin(cx.env, person, "site migration").await?;
    let mut args = args.clone();
    let propose = args.as_object_mut().and_then(|o| o.remove("propose")) == Some(Value::Bool(true));
    let request = serde_json::from_value::<Request>(args)?;
    let (review, _, _) = reviewed(cx, host, platform_zone, request, propose).await?;
    let summary = json!({
        "instance": review.source.instance,
        "account_id": review.destination.account,
        "source_account": review.source.account,
        "destination_instance": review.destination.instance,
        "destination_runtime": review.destination_runtime,
        "site": review.site,
        "live_site": review.base_url,
        "source_bucket": review.source_bucket,
        "release_inventory": review.snapshot,
        "bucket": review.request.bucket,
        "worker": review.request.worker,
        "stage_requires": "Destination Cloudflare administrator and Memberships Read, plus the passkey approval.",
        "plan": [
            format!("Reserve Worker {} and private R2 bucket {} in destination account {}.", review.request.worker, review.request.bucket, review.destination.account),
            format!("Copy and verify {} reviewed releases from {} in {}.", review.snapshot.releases, review.source_bucket.name, review.source.account),
            format!("Stage active release {} and an isolated one-hour preview.", review.snapshot.live_release),
            format!("Test the destination-only release switch to {} and restore the reviewed active release.",
                review.snapshot.drill_release.as_deref().unwrap_or("an unavailable alternate release")),
            "Upload the new Worker with preview routes disabled."
        ],
    });
    if !propose {
        return Ok(json!({"preview":summary,"applies":false}));
    }
    if review.snapshot.drill_release.is_none() {
        return Err(bad(
            "Staging needs a second verified release for the rollback drill.",
        ));
    }
    let out = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": pigeon_core::approval::Kind::LinkedPlan.name(),
            "subject": review.source.instance,
            "digest": digest(&review)?,
            "summary": summary,
            "payload": {"intent": INTENT, "request": review.request},
            "caller_id": caller.user.id,
            "approver_id": person.id,
        }),
    )
    .await?;
    Ok(json!({
        "preview": summary,
        "approval": out["record"]["id"],
        "waits_until_ms": out["record"]["expires_ms"],
    }))
}

/// The Directory key of a completed stage's receipt.
pub fn stage_key(approval: &str) -> String {
    format!("sites-account-stage:{approval}")
}

fn key(approval: &str) -> String {
    stage_key(approval)
}

/// What an instance account move needs from a completed stage receipt
/// (docs/plans/instance-account-move.md): who was staged where, and the verified live release.
/// Pure: the Directory reads it from the same receipt.
pub fn stage_facts(raw: &str) -> std::result::Result<super::account_move::StageFacts, String> {
    let staged: Staged = serde_json::from_str(raw)
        .map_err(|_| "The stage receipt is missing or unreadable.".to_string())?;
    let review = staged.review;
    Ok(super::account_move::StageFacts {
        source: review.source.instance,
        source_account: review.source.account,
        destination: review.destination.instance,
        destination_account: review.destination.account,
        worker: review.request.worker,
        bucket: review.request.bucket,
        site: review.site,
        live_release: review.snapshot.live_release,
        receipt_digest: pigeon_core::oauth::hash(raw),
    })
}

#[derive(Deserialize, Serialize)]
struct Staged {
    review: Review,
    copied: super::sites_migration_release::CopyReport,
    preview_expires_ms: f64,
    drill: releases::DrillReport,
}

pub async fn apply(
    cx: &Context<'_>,
    host: &str,
    platform_zone: &str,
    args: &Value,
) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("A known caller is required."))?;
    let person = person_of(caller).ok_or_else(|| bad("The caller needs an approving person."))?;
    crate::users::require_admin(cx.env, person, "site migration").await?;
    let approval = super::arg(args, "plan")?;
    let row = directory(cx.env, "approval.get", json!({"id":approval})).await?;
    if row["kind"] != "linked_plan" || !is_stage(&row["payload"]) {
        return Err(bad("Use a reviewed Sites migration stage approval."));
    }
    let request = serde_json::from_value::<Request>(row["payload"]["request"].clone())?;
    let (review, from, to) = reviewed(cx, host, platform_zone, request, true).await?;
    take(cx, approval, &digest(&review)?, &caller.user.id).await?;
    let token = pigeon_core::webauthn::random()?;
    tenancy::success(
        directory(
            cx.env,
            "cf.tenancy.reserve_stage",
            json!({
                "source":review.source, "destination":review.destination,
                "request":review.request,"revision":review.revision,"token":token,
                "destination_runtime":review.destination_runtime,
            }),
        )
        .await?,
    )?;
    let account = review.destination.account.clone();
    let outcome = async {
        let bucket = destination_bucket(&review.request);
        if !r2::ensure_bucket(&to, &bucket).await?.created {
            return Err(bad("The reserved destination bucket already exists."));
        }
        r2::require_private_bucket(&to, &bucket).await?;
        let source_store = MigrationStore::new(&from, &review.source_bucket, StoreMode::ReadOnly)?;
        let destination_store = MigrationStore::new(&to, &bucket, StoreMode::Stage)?;
        let copied = releases::copy(
            &source_store,
            &destination_store,
            &source_owner(&review),
            &review.snapshot,
        )
        .await?;
        let drill = releases::drill(&destination_store, &source_owner(&review), &review.snapshot).await?;
        if workers::exists(&to, &review.request.worker).await? {
            return Err(bad("The reserved destination Worker already exists."));
        }
        workers::upload(
            &to,
            &review.request.worker,
            super::plan::COMPATIBILITY_DATE,
            &[workers::Binding::R2 {
                name: "SITE".into(),
                bucket: bucket.name,
                jurisdiction: None,
            }],
            super::sites_migration_release::PREVIEW_MODULE,
        )
        .await?;
        workers::disable_workers_dev(&to, &review.request.worker).await?;
        let bearer = to
            .bearer
            .as_deref()
            .ok_or_else(|| bad("The destination link closed."))?;
        let path = format!(
            "/accounts/{}/workers/scripts/{}/subdomain",
            to.id, review.request.worker
        );
        let routing =
            pigeon_core::cloudflare::call(bearer, worker::Method::Get, &path, None).await?;
        if routing["enabled"] != false || routing["previews_enabled"] != false {
            return Err(bad(
                "Cloudflare has not confirmed both Worker preview routes disabled.",
            ));
        }
        let receipt = Staged {
            review,
            copied,
            drill,
            preview_expires_ms: worker::js_sys::Date::now() + PREVIEW_TTL_MS,
        };
        directory(
            cx.env,
            "setting.put",
            json!({
                "key":key(approval),
                "value":serde_json::to_string(&receipt)?,
                "ttl_ms":super::KEPT_MS,
            }),
        )
        .await?;
        Ok(json!({
            "stage":approval, "verified":receipt.copied, "stage_rollback": receipt.drill, "routes_enabled":false,
            "preview_url": format!("https://{host}{BROWSER_PATH}{approval}/"),
            "preview_expires_ms": receipt.preview_expires_ms,
        }))
    }
    .await;
    let finish = directory(
        cx.env,
        "cf.tenancy.finish",
        json!({"account":account,"token":token}),
    )
    .await
    .and_then(tenancy::success);
    outcome.and_then(|receipt| finish.map(|()| receipt))
}

pub const VERIFY: &str = "site_migration_verify";

/// Check a verified staged release privately. Only the file's status and metadata leave Core.
pub async fn verify(cx: &Context<'_>, host: &str, args: &Value) -> Result<Value> {
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("A known administrator is required."))?;
    crate::users::require_admin(cx.env, person, "verify staged site").await?;
    let approval = super::arg(args, "plan")?;
    let path = super::arg(args, "path")?;
    let (file, _) = staged_file(cx, host, person, approval, path, false).await?;
    Ok(match file {
        Some(file) => json!({
            "stage":approval, "status":file.status, "entry":file.entry,
            "release":file.release, "commit":file.commit,
        }),
        None => json!({"stage":approval, "status":404}),
    })
}

async fn staged_file(
    cx: &Context<'_>,
    host: &str,
    person: &crate::users::User,
    approval: &str,
    path: &str,
    expiring: bool,
) -> Result<(Option<releases::PreviewFile>, String)> {
    let raw = directory(cx.env, "setting.get", json!({"key":key(approval)})).await?;
    let staged: Staged = serde_json::from_str(
        raw.as_str()
            .ok_or_else(|| bad("The migration has no completed stage receipt."))?,
    )?;
    if expiring && worker::js_sys::Date::now() >= staged.preview_expires_ms {
        return Err(bad("The staged browser preview expired."));
    }
    let review = &staged.review;
    let destination = one(cx.env, &review.destination.instance)
        .await?
        .ok_or_else(|| bad("The destination instance is unknown."))?;
    let (identity, account) = linked_identity(cx, host, &destination, Some(person)).await?;
    if identity.account != review.destination.account
        || identity.version != review.destination.version
        || identity.linked_ms != review.destination.linked_ms
    {
        return Err(bad("The reviewed destination record or link changed."));
    }
    let group = tenancy::group(cx.env, &identity.account)
        .await?
        .filter(|group| group.active.is_none())
        .ok_or_else(|| bad("The staged inventory is missing or active."))?;
    if resources(&review.request).iter().any(|resource| {
        !group
            .owner(resource)
            .is_some_and(|claim| claim.owner == review.source.instance)
    }) {
        return Err(bad(
            "The release's staged resources are no longer claimed by the source.",
        ));
    }
    let bucket = destination_bucket(&review.request);
    r2::require_private_bucket(&account, &bucket).await?;
    let store = MigrationStore::new(&account, &bucket, StoreMode::ReadOnly)?;
    let file = releases::preview_file(
        &store,
        &source_owner(review),
        &review.snapshot.live_release,
        path,
    )
    .await?;

    Ok((file, staged.review.base_url))
}
