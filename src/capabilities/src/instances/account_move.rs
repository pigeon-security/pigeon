//! Moving an instance to another linked Cloudflare account the owner controls
//! (docs/plans/instance-account-move.md). One passkey-approved Directory change reassigns the
//! record and its OAuth link: the instance leaves its source account's tenancy group (as
//! departed, its claims and names kept for a later cleanup) and joins the destination's as a
//! resident beside that account's incumbent, adopting the Worker and bucket a completed
//! Sites stage already reserved for it there. No provider resource is written or removed: the
//! live site and mail keep running in the source until the zone move.

use pigeon_core::{oauth::hash, r2, workers};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Error, Result};

use super::{
    Context,
    plan::Ledger,
    record::{self, AccountRef, Instance, Target},
    tenancy::{self, Adoption, Group, Kind, Resource},
};
use crate::{
    linked,
    membership::{self, Role},
    users::{directory, person_of},
};

pub const PLAN: &str = "instance_account_move_plan";
pub const APPLY: &str = "instance_account_move_apply";
pub const INTENT: &str = "instance_account_move_v1";
/// The Directory op that makes the move.
pub const OP: &str = "cf.tenancy.move";
/// How long a proposed move waits for the passkey.
const PENDING_MS: i64 = 30 * 60_000;

fn bad(reason: &str) -> Error {
    Error::RustError(reason.into())
}

/// Where the moved instance's source link is kept: only for reading the source account during
/// the zone move (its snapshot and data copy) and its later cleanup.
pub fn source_link_key(instance: &str) -> String {
    format!("linked:moved-from:{instance}")
}

/// Where the source account's ledger of the moved instance is kept, for the later cleanup.
pub fn archived_ledger_key(instance: &str, account: &str) -> String {
    format!("ledger-moved:{instance}:{account}")
}

/// Where the move's receipt is kept.
pub fn receipt_key(instance: &str) -> String {
    format!("account-move:{instance}")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The instance to move.
    pub instance: String,
    /// The destination account's incumbent: its link, owned by the approving owner, names the
    /// account the instance moves to.
    pub destination: String,
    /// The completed Sites stage (its approval id) that staged this instance's site there.
    pub stage: String,
}

/// What a completed stage receipt proves (`sites_migration::stage_facts`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StageFacts {
    pub source: String,
    pub source_account: String,
    pub destination: String,
    pub destination_account: String,
    pub worker: String,
    pub bucket: String,
    pub site: String,
    pub live_release: String,
    pub receipt_digest: String,
}

/// The identities a move pins. The Directory checks each again when it makes the move.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pinned {
    pub request: Request,
    /// The source record's version.
    pub version: u64,
    pub from: String,
    pub to: String,
    /// The digest of the instance's saved link to `from`.
    pub link_digest: String,
    pub destination_version: u64,
    pub destination_linked_ms: i64,
    pub source_revision: u64,
    pub destination_revision: u64,
    /// The stage receipt's digest.
    pub stage_digest: String,
}

/// What happens later to one resource the source ledger lists: nothing is left without a step.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Fate {
    pub what: String,
    pub name: String,
    pub later: String,
}

/// The move's receipt, kept in the Directory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Moved {
    pub instance: String,
    pub from: String,
    pub to: String,
    pub destination: String,
    pub stage: String,
    pub version: u64,
    pub worker: String,
    pub bucket: String,
    pub site: String,
    pub live_release: String,
    pub zones: Vec<String>,
    pub moved_ms: i64,
}

/// Why `record` cannot move with this first version, if it cannot: only a dedicated instance
/// whose footprint is one public site, its own Worker, a Data store run inline (bucket and D1),
/// its mail, custom domains and redirects. Anything holding keys, queues, Containers or other
/// buckets in the source account needs a decision first.
pub fn move_problem(record: &Instance) -> Option<&'static str> {
    if record.shared_sites {
        return Some("A Shared Sites tenant changes account through admission, not a move.");
    }
    if !matches!(
        record.account,
        AccountRef::Linked {
            account_id: Some(_)
        }
    ) {
        return Some("Only an instance bound to an exact linked account can move.");
    }
    if record.platform.is_some() {
        return Some("The platform's own instance does not move.");
    }
    if record.sites.len() != 1
        || record.worker.is_none()
        || record.sites.iter().any(|site| {
            site.auth.is_some()
                || site.path_mount().is_some()
                || site
                    .targets
                    .iter()
                    .any(|target| matches!(target, Target::Subdomain { .. } | Target::Zone { .. }))
        })
        || !super::site_mount::configured(record).is_empty()
    {
        return Some(
            "A move carries one public site with its own Worker and custom domains: no platform \
             subdomain, protected site or path mount.",
        );
    }
    if crate::data_store::enabled(record) && !crate::data_store::inline(record) {
        return Some("A Data store in its own Worker does not move yet.");
    }
    if crate::data_store::backup(record).is_some()
        || crate::data_store::mail_import_enabled(record)
        || crate::data_store::mail_import_audit_bucket(record).is_some()
        || super::data_ingest_runtime::configured(record).is_some()
        || super::data_mint::wanted(record)
        || crate::ingest::connections::uses_owned_credentials(record)
        || tenancy::needs_secrets(record)
        || crate::jobs_audit::configured_bucket(record).is_some()
        || record.capabilities.contains_key("secrets")
        || record
            .capabilities
            .values()
            .any(|settings| settings.placement == Some(crate::catalogue::Placement::OwnWorker))
    {
        return Some(
            "Backup, mail import, ingest runtimes or keys, minted publishers, Secrets Store \
             slots, Jobs audit buckets and capability Workers stay in the source account: \
             decide each before moving.",
        );
    }
    None
}

/// The record as it is in the destination: the same instance, one version on, naming the
/// destination account, served by the staged Worker from the staged bucket. The staged bucket
/// has no jurisdiction.
pub fn moved_record(
    prior: &Instance,
    to: &str,
    worker: &str,
    bucket: &str,
) -> std::result::Result<Instance, String> {
    let mut next = prior.clone();
    next.account = AccountRef::Linked {
        account_id: Some(to.into()),
    };
    next.version = prior
        .version
        .checked_add(1)
        .ok_or("The record version is exhausted.")?;
    next.worker = Some(worker.into());
    next.worker_override = record::worker_for(&next).ok().flatten().as_deref() != Some(worker);
    let default_bucket = record::bucket_for(&next);
    for site in &mut next.sites {
        site.bucket = bucket.into();
        site.jurisdiction = None;
        site.bucket_override = default_bucket.as_deref() != Some(bucket);
    }
    Ok(next)
}

/// The destination ledger the move starts: the staged Worker (its digest the stage's preview,
/// so the first apply replaces it with the full Worker) and the staged bucket.
pub fn seeded_ledger(worker: &str, bucket: &str) -> Ledger {
    Ledger {
        buckets: vec![bucket.into()],
        workers: vec![(worker.into(), "staged-preview".into())],
        ..Ledger::default()
    }
}

/// What later step takes care of each resource the source ledger lists. A resource with no
/// planned step refuses the move.
pub fn fates(prior: &Instance, ledger: &Ledger) -> std::result::Result<Vec<Fate>, String> {
    let data = crate::data_store::store_name(prior);
    let data_on = crate::data_store::enabled(prior);
    let hosts: Vec<&str> = prior
        .sites
        .iter()
        .flat_map(|site| &site.targets)
        .filter_map(|target| match target {
            Target::Domain { hostname } => Some(hostname.as_str()),
            _ => None,
        })
        .chain(prior.redirects.iter().map(|r| r.host.as_str()))
        .collect();
    let fate = |what: &str, name: &str, later: &str| Fate {
        what: what.into(),
        name: name.into(),
        later: later.into(),
    };
    let mut out = Vec::new();
    let refuse = |what: &str, name: &str| {
        Err(format!(
            "The source {what} {name} has no planned step after the move. Decide it first."
        ))
    };
    for (name, _) in &ledger.workers {
        if prior.worker.as_deref() != Some(name.as_str()) {
            return refuse("Worker", name);
        }
        out.push(fate(
            "worker",
            name,
            "keeps serving in the source until the zone moves; the staged Worker replaces it; \
             removed by the later source cleanup",
        ));
    }
    for name in &ledger.buckets {
        if prior.sites.iter().any(|site| &site.bucket == name) {
            out.push(fate(
                "bucket",
                name,
                "its releases were copied by the stage; kept for the later source cleanup",
            ));
        } else if data_on && *name == data {
            out.push(fate(
                "bucket",
                name,
                "copied and verified by zone_move_apply (copy); kept for the later source cleanup",
            ));
        } else {
            return refuse("bucket", name);
        }
    }
    for name in &ledger.databases {
        if !(data_on && *name == data) {
            return refuse("D1 database", name);
        }
        out.push(fate(
            "database",
            name,
            "copied and verified by zone_move_apply (copy); kept for the later source cleanup",
        ));
    }
    for name in &ledger.domains {
        if !hosts.contains(&name.as_str()) {
            return refuse("custom domain", name);
        }
        out.push(fate(
            "domain",
            name,
            "moves with the zone; attached to the moved Worker by instance_apply in the \
             destination",
        ));
    }
    for zone in &ledger.email_zones {
        if !prior.zones.contains(zone) {
            return refuse("Email Routing zone", zone);
        }
        out.push(fate(
            "email routing",
            zone,
            "moves with the zone; Email Routing, catch-all and rules are set again by \
             instance_apply in the destination",
        ));
    }
    for (zone, rule) in &ledger.email_rules {
        out.push(fate(
            "email rule",
            &format!("{zone}/{rule}"),
            "set again by instance_apply in the destination",
        ));
    }
    if let Some(name) = ledger
        .jobs_audit_buckets
        .first()
        .or(ledger.subdomains.first())
        .or(ledger.secrets_stores.first())
        .or(ledger.queues.first())
    {
        return refuse("resource", name);
    }
    if ledger.multipart.is_some() || !ledger.multipart_retired.is_empty() {
        return refuse("minted token", "of the multipart publisher");
    }
    Ok(out)
}

/// The move made: the moved record, its destination ledger, both groups after, and what
/// happens later to every source resource.
#[derive(Debug)]
pub struct Transition {
    pub record: Instance,
    pub ledger: Ledger,
    pub source: Group,
    pub destination: Group,
    pub fates: Vec<Fate>,
    pub receipt: Moved,
}

/// Check every pinned identity and make the move on copies of both groups. Pure: the planner
/// and the Directory run it on what each reads.
#[allow(clippy::too_many_arguments)]
pub fn transition(
    pinned: &Pinned,
    prior: &Instance,
    ledger: &Ledger,
    destination_record: &Instance,
    source: &Group,
    destination: &Group,
    stage: &StageFacts,
    time: i64,
) -> std::result::Result<Transition, String> {
    let request = &pinned.request;
    if prior.id != request.instance || prior.version != pinned.version {
        return Err("The instance record changed. Plan the move again.".into());
    }
    if let Some(reason) = move_problem(prior) {
        return Err(reason.into());
    }
    if tenancy::linked_id(prior) != Some(pinned.from.as_str())
        || pinned.from == pinned.to
        || source.account_id != pinned.from
        || destination.account_id != pinned.to
    {
        return Err("The source and destination accounts must be the record's and another.".into());
    }
    if destination_record.id != request.destination
        || destination_record.version != pinned.destination_version
        || tenancy::linked_id(destination_record) != Some(pinned.to.as_str())
        || destination
            .incumbent
            .as_ref()
            .is_none_or(|owner| owner.instance != destination_record.id)
    {
        return Err("The destination must be its account's own incumbent, unchanged.".into());
    }
    let site = match &prior.publishing {
        Some(pigeon_core::site_publish::Profile::Enabled { site }) => site.as_str(),
        _ => return Err("The moving instance has no published site.".into()),
    };
    if stage.source != prior.id
        || stage.source_account != pinned.from
        || stage.destination != destination_record.id
        || stage.destination_account != pinned.to
        || stage.site != site
        || stage.receipt_digest != pinned.stage_digest
    {
        return Err("The completed stage is not this instance's site in this destination.".into());
    }
    if source.revision != pinned.source_revision
        || destination.revision != pinned.destination_revision
    {
        return Err("An account inventory changed. Plan the move again.".into());
    }
    source
        .prepare(prior, &[])
        .map_err(|why| format!("The source ownership is not current: {why}"))?;
    let fates = fates(prior, ledger)?;
    let record = moved_record(prior, &pinned.to, &stage.worker, &stage.bucket)?;
    let mut released = source.clone();
    let from = released.release_moved(&prior.id, &pinned.to, pinned.source_revision, time)?;
    let seeded = seeded_ledger(&stage.worker, &stage.bucket);
    let mut admitted = destination.clone();
    let staged = [
        Resource {
            kind: Kind::Worker,
            id: stage.worker.clone(),
        },
        Resource {
            kind: Kind::Bucket,
            id: stage.bucket.clone(),
        },
    ];
    admitted.admit_moved(
        &record,
        &from,
        &staged,
        pinned.destination_revision,
        Adoption {
            linked_ms: 0,
            ledger_digest: hash(&serde_json::to_string(&seeded).map_err(|e| e.to_string())?),
            evidence_digest: stage.receipt_digest.clone(),
            converted_ms: time,
        },
    )?;
    let receipt = Moved {
        instance: prior.id.clone(),
        from: pinned.from.clone(),
        to: pinned.to.clone(),
        destination: destination_record.id.clone(),
        stage: request.stage.clone(),
        version: record.version,
        worker: stage.worker.clone(),
        bucket: stage.bucket.clone(),
        site: stage.site.clone(),
        live_release: stage.live_release.clone(),
        zones: record.zones.clone(),
        moved_ms: time,
    };
    Ok(Transition {
        record,
        ledger: seeded,
        source: released,
        destination: admitted,
        fates,
        receipt,
    })
}

fn digest(pinned: &Pinned, transition: &Transition) -> Result<String> {
    Ok(hash(&serde_json::to_string(&(
        INTENT,
        pinned,
        &transition.record,
        &transition.fates,
    ))?))
}

/// Read and check everything the move pins, as of now; the staged site is proven live in the
/// destination with the approving owner's own destination link.
async fn reviewed(
    cx: &Context<'_>,
    host: &str,
    request: Request,
    person: &crate::users::User,
) -> Result<(Pinned, Transition)> {
    let env = cx.env;
    membership::require(env, person, Some(&request.instance), Role::Owner).await?;
    crate::users::require_admin(env, person, "instance account move").await?;
    let prior = super::one(env, &request.instance)
        .await?
        .ok_or_else(|| bad("The instance is unknown."))?;
    let from = tenancy::linked_id(&prior)
        .ok_or_else(|| bad("The instance names no linked account."))?
        .to_string();
    if linked::link(env, &prior.id)
        .await?
        .is_none_or(|link| link.account_id != from)
    {
        return Err(bad("The instance's saved link does not match its account."));
    }
    let link_digest = linked::unlink_digest(env, &prior.id)
        .await?
        .ok_or_else(|| bad("The instance is not linked."))?;
    let destination_record = super::one(env, &request.destination)
        .await?
        .ok_or_else(|| bad("The destination instance is unknown."))?;
    let to = tenancy::linked_id(&destination_record)
        .ok_or_else(|| bad("The destination names no linked account."))?
        .to_string();
    let destination_link = linked::link(env, &destination_record.id)
        .await?
        .filter(|link| link.account_id == to && link.owned_by(&person.id))
        .ok_or_else(|| {
            bad("The approving owner must own the destination's link to its account.")
        })?;
    let source = tenancy::group(env, &from)
        .await?
        .ok_or_else(|| bad("The source account has no tenancy inventory."))?;
    let destination = tenancy::group(env, &to)
        .await?
        .ok_or_else(|| bad("The destination account has no tenancy inventory."))?;
    let raw = directory(
        env,
        "setting.get",
        json!({"key": super::sites_migration::stage_key(&request.stage)}),
    )
    .await?;
    let stage = super::sites_migration::stage_facts(raw.as_str().unwrap_or_default())
        .map_err(|why| bad(&why))?;
    // The staged release, live in the destination: private bucket, its live pointer the one
    // the stage verified, and the staged Worker there.
    let account = linked::account_for_bound(env, host, &destination_record.id, &to).await?;
    let bucket = r2::Bucket {
        name: stage.bucket.clone(),
        jurisdiction: None,
    };
    r2::require_private_bucket(&account, &bucket).await?;
    let bearer = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The destination link closed."))?;
    let live = r2::get_bounded_with(bearer, &to, &bucket, r2::LIVE, 128).await?;
    if live
        .as_deref()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        != Some(stage.live_release.clone())
    {
        return Err(bad(
            "The staged bucket no longer holds the stage's verified live release.",
        ));
    }
    if !workers::exists(&account, &stage.worker).await? {
        return Err(bad("The staged Worker is not in the destination account."));
    }
    let pinned = Pinned {
        request,
        version: prior.version,
        from,
        to,
        link_digest,
        destination_version: destination_record.version,
        destination_linked_ms: destination_link.linked_ms,
        source_revision: source.revision,
        destination_revision: destination.revision,
        stage_digest: stage.receipt_digest.clone(),
    };
    let ledger = super::ledger(env, &pinned.request.instance).await?;
    let transition = transition(
        &pinned,
        &prior,
        &ledger,
        &destination_record,
        &source,
        &destination,
        &stage,
        0,
    )
    .map_err(|why| bad(&why))?;
    Ok((pinned, transition))
}

fn summary(pinned: &Pinned, transition: &Transition) -> Value {
    let record = &transition.record;
    json!({
        "instance": pinned.request.instance,
        "from_account": pinned.from,
        "to_account": pinned.to,
        "destination_incumbent": pinned.request.destination,
        "stage": pinned.request.stage,
        "record": {
            "version": record.version,
            "worker": record.worker,
            "bucket": record.sites.first().map(|site| &site.bucket),
            "zones": record.zones,
        },
        "source_resources": transition.fates,
        "plan": [
            format!("Move {} from account {} to account {}: its record, and its OAuth link (kept read-only for the zone move).", pinned.request.instance, pinned.from, pinned.to),
            format!("Release it from {}'s inventory: its claims and names stay reserved there until a separate cleanup; tenants are untouched.", pinned.from),
            format!("Admit it to {}'s inventory beside {}, adopting the staged Worker and bucket and reserving the names its record derives.", pinned.to, pinned.request.destination),
            "Write nothing in either Cloudflare account: the live site and mail keep running in the source until the zone moves.".to_string(),
        ],
        "after": [
            "Link the instance to the destination account (Cloudflare link → Link).",
            "Review incumbent changes (re-review) in the destination.",
            "Follow zone_move_plan's checklist.",
        ],
    })
}

pub async fn plan(cx: &Context<'_>, host: &str, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("A known caller is required."))?;
    let person = person_of(caller).ok_or_else(|| bad("The caller needs an approving person."))?;
    let mut args = args.clone();
    let propose = args.as_object_mut().and_then(|o| o.remove("propose")) == Some(Value::Bool(true));
    let request: Request = serde_json::from_value(args)?;
    let (pinned, transition) = reviewed(cx, host, request, person).await?;
    let preview = summary(&pinned, &transition);
    if !propose {
        return Ok(json!({"preview": preview, "applies": false}));
    }
    let out = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": pigeon_core::approval_grant::ACCOUNT_MOVE_KIND,
            "subject": pinned.request.instance,
            "digest": digest(&pinned, &transition)?,
            "summary": preview,
            "payload": {"intent": INTENT, "request": pinned.request},
            "caller_id": caller.user.id,
            "approver_id": person.id,
            "pending_ms": PENDING_MS,
        }),
    )
    .await?;
    Ok(json!({
        "preview": preview,
        "approval": out["record"]["id"],
        "waits_until_ms": out["record"]["expires_ms"],
        "next": format!("Approve it with your passkey, then call {APPLY} with this plan."),
    }))
}

pub async fn apply(cx: &Context<'_>, host: &str, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("A known caller is required."))?;
    let person = person_of(caller).ok_or_else(|| bad("The caller needs an approving person."))?;
    let approval = crate::arg(args, "plan")?;
    let row = directory(cx.env, "approval.get", json!({"id": approval})).await?;
    if row["kind"] != pigeon_core::approval_grant::ACCOUNT_MOVE_KIND
        || row["payload"]["intent"] != INTENT
    {
        return Err(bad("Use an approved instance account move."));
    }
    let request: Request = serde_json::from_value(row["payload"]["request"].clone())?;
    let (pinned, transition) = reviewed(cx, host, request, person).await?;
    super::take(
        cx,
        approval,
        &digest(&pinned, &transition)?,
        &caller.user.id,
    )
    .await?;
    tenancy::success(directory(cx.env, OP, json!({"pinned": pinned, "person": person.id})).await?)?;
    Ok(json!({
        "moved": pinned.request.instance,
        "from_account": pinned.from,
        "to_account": pinned.to,
        "record_version": transition.record.version,
        "next": [
            "Link the instance to the destination account: Cloudflare link → Link, and pick the destination account at Cloudflare.",
            "Review incumbent changes in the destination's Cloudflare link panel.",
            "Then follow zone_move_plan.",
        ],
    }))
}
