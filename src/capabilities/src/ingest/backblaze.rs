//! The instance-owned Backblaze data-ingest adapter. The source and its credential are
//! independent of the backup connection and of legacy Storage accounts.
//!
//! It is also the Cloudflare Container adapter for a named Scaleway connection planned with
//! `host: "cloudflare"` (docs/plans/scaleway-on-container.md): the same runner image, run
//! controls and Jobs record, with a Scaleway S3 source read through the owning Data Worker's
//! run grant. The approval's adapter stays `backblaze`, which routes start to this module.

use pigeon_core::r2::{self, Bucket};
use pigeon_core::s3::{self, Endpoint};
use pigeon_ingest::archive::Limits;
use pigeon_ingest::audit::{
    Cleanup, PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal,
};
use pigeon_ingest::backblaze::Source;
pub use pigeon_ingest::container_job::TERMINAL_PATH;
use pigeon_ingest::container_job::{self, Outcome, Terminal, TerminalNotice};
use pigeon_ingest::estimate::{self, Host};
use pigeon_ingest::manifest::{DestSpec, JobSpec, SourceSpec, job_key};
use pigeon_ingest::protocol::{self, StartRequest};
use pigeon_ingest::shard;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Method, Request, Response, Result};

use crate::data_store;
use crate::instances::{self, record::Instance};
use crate::jobs_audit::{self, ExportStatus};
use crate::{Context, to_value, users::directory};

use super::{Ingest, KEPT_MS, KIND, PENDING_MS, RunRecord, bad, data_enabled, scaleway_source};
use super::{connections, managed_destination, throughput};
use super::{
    execution_binding, hosts, index_key, keep, net, now_ms, runs_of, save_run, secret_value,
    setting, today, unready,
};

const ADAPTER: &str = "backblaze";
const MAX_CALLBACK_BYTES: usize = 8 * 1024;
const MICROS_PER_HOUR: u128 = 400_000;

pub(crate) fn source(record: &Instance) -> Option<&Source> {
    record.capabilities.get(super::NAME)?.backblaze.as_ref()
}

pub(crate) fn source_slot(instance: &str) -> String {
    if instance.bytes().all(|value| value.is_ascii_alphanumeric()) {
        format!("INGEST_B2_{}", instance.to_ascii_uppercase())
    } else {
        let hash = pigeon_core::oauth::hash(instance);
        format!(
            "INGEST_B2_HASH_{}",
            pigeon_core::sign::hex(hash.as_bytes())[..32].to_ascii_uppercase()
        )
    }
}

fn connection(record: &Instance) -> Result<&Source> {
    if !data_enabled(record) {
        return Err(bad("Enable Data and Data Ingest on this instance first."));
    }
    let binding = source(record)
        .ok_or_else(|| bad("Configure this instance's approved read-only Backblaze source."))?;
    binding.validate().map_err(bad)?;
    separate_backup(record, binding)?;
    Ok(binding)
}

/// What a shared account tenant may run on its Cloudflare Container
/// (docs/plans/shared-tenant-backblaze.md): only a named Backblaze connection whose read key is
/// held in the owning account (`owned`: its own `INGEST_SRC_` slot, bound only into its own Data
/// Worker, the run writing through its managed destination). Never the single-source field, a
/// platform-sealed key carried in the start request, nor a Scaleway source on the Container
/// (`scaleway_source::record_host`). A dedicated instance is unchanged.
pub fn tenant_custody(
    record: &Instance,
    connection: Option<&connections::Binding>,
    owned: bool,
) -> std::result::Result<(), &'static str> {
    if !record.shared_sites {
        return Ok(());
    }
    match connection {
        Some(connections::Binding::Backblaze(_)) if owned => Ok(()),
        Some(connections::Binding::Backblaze(_)) => Err(
            "A shared account tenant's Backblaze key is held in its own account: use the owning \
             account for this connection and set its key there first.",
        ),
        Some(connections::Binding::Scaleway(_)) => Err(
            "A shared account tenant runs Scaleway ingest on a Scaleway Instance only (host \"scaleway\").",
        ),
        _ => Err(
            "A shared account tenant runs a Cloudflare Container only for a named Backblaze connection.",
        ),
    }
}

fn separate_backup(record: &Instance, binding: &Source) -> Result<()> {
    if data_store::settings(record)
        .and_then(|settings| settings.backup.as_ref())
        .is_some_and(|backup| backup.bucket.eq_ignore_ascii_case(&binding.bucket))
    {
        return Err(bad(
            "Backblaze ingest and backup must use separate buckets.",
        ));
    }
    Ok(())
}

async fn source_keys(record: &Instance, env: &Env) -> Result<String> {
    let name = source_slot(&record.id);
    let pair = secret_value(env, &name).await.ok_or_else(|| {
        bad(format!(
            "Bind the read-only Backblaze source key as {name}."
        ))
    })?;
    s3::parse_keys(&pair).map_err(|_| bad("the saved Backblaze source key is invalid"))?;
    Ok(pair)
}

async fn sample(source: &SourceSpec, pair: &str) -> Result<s3::Listing> {
    let SourceSpec::S3 {
        endpoint,
        region,
        bucket,
        prefix,
        ..
    } = source
    else {
        return Err(bad("Backblaze requires an S3 source"));
    };
    let endpoint = Endpoint {
        base: endpoint.clone(),
        region: region.clone(),
    };
    let key = s3::parse_keys(pair)?;
    let query = s3::list_objects_query(
        Some(prefix.as_str()).filter(|prefix| !prefix.is_empty()),
        None,
        1000,
        None,
    );
    let mut response = s3::send(
        Method::Get,
        &endpoint,
        &s3::object_path(bucket, ""),
        &query,
        &[],
        &key,
    )
    .await
    .map_err(|_| bad("The bound key could not list the approved Backblaze prefix."))?;
    s3::parse_list_objects(&response.text().await?)
        .map_err(|_| bad("Backblaze returned an unreadable object listing."))
}

pub(crate) async fn check_key(record: &Instance, pair: &str) -> Result<Value> {
    let binding = connection(record)?;
    let approved = binding.bind(None).map_err(bad)?;
    let SourceSpec::S3 {
        endpoint,
        bucket,
        prefix,
        ..
    } = &approved
    else {
        return Err(bad("Backblaze requires an S3 source"));
    };
    let keys = s3::parse_keys(pair)?;
    s3::verify_backblaze_read_key(endpoint, bucket, prefix, &keys).await?;
    let listing = sample(&approved, pair).await?;
    Ok(json!({ "instance": record.id, "verified": true, "sample_count": listing.objects.len() }))
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Execution {
    account: String,
    audit_bucket: String,
    worker: String,
    image: String,
    max_minutes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection: Option<connections::Pin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<managed_destination::Reviewed>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    owned_source: bool,
    /// Containers the run is split into (docs/plans/ingest-bytes.md); 1, and omitted, for an
    /// unsharded run, so older approvals keep their digests.
    #[serde(default = "one_shard", skip_serializing_if = "unsharded")]
    shards: u32,
}

fn one_shard() -> u32 {
    1
}

fn unsharded(shards: &u32) -> bool {
    *shards <= 1
}

/// The `shards` argument: 1 to 8 containers, 1 by default.
fn shards_arg(args: &Value) -> Result<u32> {
    match args.get("shards") {
        None | Some(Value::Null) => Ok(1),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=shard::MAX_SHARDS).contains(n))
            .ok_or_else(|| bad(format!("shards must be from 1 to {}", shard::MAX_SHARDS))),
    }
}

/// Each shard's share of an approved run grant: the floor, so the shares stay within it.
fn shard_review(
    reviewed: &managed_destination::Reviewed,
    shards: u32,
) -> managed_destination::Reviewed {
    managed_destination::Reviewed {
        origin: reviewed.origin.clone(),
        max_bytes: shard::share(reviewed.max_bytes, shards),
        max_objects: shard::share(reviewed.max_objects, shards),
    }
}

struct Ready {
    execution: Execution,
    account: pigeon_core::Account,
    bucket: Bucket,
    source: SourceSpec,
    source_keys: String,
    dest_keys: String,
    managed: Option<managed_destination::Binding>,
    worker_key: String,
    revision: String,
}

#[allow(clippy::too_many_arguments)]
async fn ready(
    cap: &Ingest,
    record: &Instance,
    env: &Env,
    source: SourceSpec,
    max_minutes: u64,
    source_keys: String,
    scoped: Option<(connections::Pin, managed_destination::Reviewed, bool)>,
    granted: bool,
) -> Result<Ready> {
    if data_store::inline(record) {
        return Err(bad(
            "Container ingest needs Data deployed in its own Worker with an ingest container attached.",
        ));
    }
    let account = cap.checked_link(env, record).await?;
    let bucket = Bucket {
        name: data_store::store_name(record),
        jurisdiction: None,
    };
    let audit_bucket = jobs_audit::configured_bucket(record)
        .filter(|name| *name != bucket.name)
        .ok_or_else(|| {
            bad("Set up a separate private Jobs audit bucket before planning Container ingest.")
        })?;
    for name in [&bucket.name, audit_bucket] {
        r2::require_private_bucket(
            &account,
            &Bucket {
                name: name.to_string(),
                jurisdiction: None,
            },
        )
        .await
        .map_err(|_| {
            bad(format!(
                "The expected private R2 bucket {name} could not be verified."
            ))
        })?;
    }
    let (managed, dest_keys, connection, destination, owned_source) =
        if let Some((pin, reviewed, owned)) = scoped {
            let target = managed_destination::ready(env, record).await?;
            if target.origin != reviewed.origin {
                return Err(bad(
                    "the approved Backblaze destination changed; plan again",
                ));
            }
            (
                Some(target),
                String::new(),
                Some(pin),
                Some(reviewed),
                owned,
            )
        } else {
            let dest_slot = hosts::r2_slot(&record.id);
            let dest_keys = secret_value(env, &dest_slot).await.ok_or_else(|| {
                bad(format!(
                    "Bind an object key scoped to {} as {dest_slot}.",
                    bucket.name
                ))
            })?;
            let keys = s3::parse_keys(&dest_keys)
                .map_err(|_| bad("the saved R2 destination key is invalid"))?;
            let data_endpoint = Endpoint {
                base: hosts::r2_endpoint(&account.id),
                region: "auto".into(),
            };
            s3::send(
                Method::Head,
                &data_endpoint,
                &s3::object_path(&bucket.name, ""),
                &[],
                &[],
                &keys,
            )
            .await
            .map_err(|_| bad("The bound R2 key cannot read the approved Data bucket."))?;
            (None, dest_keys, None, None, false)
        };
    let (worker, worker_key) = data_store::reach(env, record).await?;
    execution_binding(Host::Cloudflare, Some(&worker), None)?;
    let reply = net::data_post(&worker, container_job::READY_PATH, &worker_key, now_ms(), &json!({}))
        .await
        .map_err(|_| bad("The Data Worker has no reachable ingest container. Deploy its reviewed runtime configuration."))?;
    let reply: Value = serde_json::from_str(&reply)?;
    let revision = reply["image_revision"]
        .as_str()
        .filter(|revision| container_job::valid_revision(revision));
    let image = reply["image"]
        .as_str()
        .filter(|image| container_job::valid_image(image, &account.id));
    let (Some(revision), Some(image)) = (
        revision.filter(|_| reply["jobs_origin"] == format!("https://{}", cap.host_name())),
        image,
    ) else {
        return Err(bad(
            "The Data Worker needs a named ingest container image and the Jobs callback configured.",
        ));
    };
    let runtime = crate::instances::data_ingest_runtime::configured(record);
    if (connection.is_some() && runtime.is_none())
        || runtime.is_some_and(|expected| expected.image != image || expected.revision != revision)
    {
        return Err(bad(if runtime.is_none() {
            "This instance pins no ingest runner image: a Cloudflare Container runs the runner pinned on its Backblaze connections (runtime), and none has one."
        } else {
            "The Data Worker does not run the approved ingest container. Apply its instance plan first."
        }));
    }
    let (field, version) = container_job::GRANTED_SOURCE;
    if granted && reply[field].as_u64() != Some(version) {
        return Err(bad(
            "The Data Worker cannot yet give a Cloudflare Container a Scaleway read grant. Apply the instance's plan to redeploy its Data Worker (no run may be live then).",
        ));
    }
    Ok(Ready {
        execution: Execution {
            account: account.id.clone(),
            audit_bucket: audit_bucket.to_string(),
            worker,
            image: image.to_string(),
            max_minutes,
            connection,
            destination,
            owned_source,
            shards: 1,
        },
        account,
        bucket,
        source,
        source_keys,
        dest_keys,
        managed,
        worker_key,
        revision: revision.to_string(),
    })
}

#[derive(Serialize)]
struct Payload<'a> {
    adapter: &'static str,
    job: &'a JobSpec,
    execution: &'a Execution,
}

fn payload(job: &JobSpec, execution: &Execution) -> Value {
    to_value(Payload {
        adapter: ADAPTER,
        job,
        execution,
    })
}

pub(crate) async fn plan(
    cap: &Ingest,
    cx: &Context<'_>,
    record: &Instance,
    args: &Value,
) -> Result<Value> {
    super::no_transform_links(args)?;
    let env = cx.env;
    let caller = cx
        .caller
        .ok_or_else(|| bad("planning needs a known caller"))?;
    let person = caller
        .acting_for
        .as_ref()
        .ok_or_else(|| bad("the caller acts for no person who could approve this"))?;
    if !args.as_object().is_some_and(|fields| {
        fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "instance"
                    | "source"
                    | "connection"
                    | "prefix"
                    | "size_bytes"
                    | "objects"
                    | "continue"
                    | "only"
                    | "max_live_bytes"
                    | "dry_run"
                    | "fingerprints"
                    | "shards"
                    | "revalidate"
                    | "host"
            )
        })
    }) {
        return Err(bad(
            "The Cloudflare Container plan takes the approved source, prefix, size, object count, continue, only, dry-run, fingerprint, shards, revalidate and host options.",
        ));
    }
    let shards = shards_arg(args)?;
    let prefix = args
        .get("prefix")
        .map(|value| value.as_str().ok_or_else(|| bad("prefix must be text")))
        .transpose()?;
    let objects_arg = throughput::objects_arg(args)?;
    let linked = cap.checked_link(env, record).await?;
    let store = data_store::store_name(record);
    let only = throughput::only_arg(args)?;
    let only_large = only.too_large;
    let revalidate = throughput::revalidate_arg(args)?;
    let mut picked = None;
    let mut retried: Option<throughput::FailedPick> = None;
    let continued = match args.get("continue").filter(|v| !v.is_null()) {
        Some(prior) => {
            let prior = prior
                .as_str()
                .filter(|run| container_job::valid_run(run))
                .ok_or_else(|| bad("continue must be a Cloudflare Container run id"))?;
            if only.any() && shards > 1 {
                return Err(bad("a pick-up is one run; it is not split"));
            }
            if only.failed && !only_large {
                // A new run from the beginning taking only the keys that failed in `prior`'s
                // chain (a sharded run: in every shard's), behind a fenced resume
                // (docs/plans/ingest-retry.md). It is never a shard and is not split.
                let found = throughput::failed(env, &linked, &store, &record.id, prior).await?;
                let mut job = found.job.clone();
                job.shard = None;
                retried = Some(found);
                Some((job, pigeon_ingest::manifest::fenced(prior)))
            } else if let Some(parts) = shard_runs(env, &record.id, prior).await? {
                return Err(bad(if only_large {
                    format!(
                        "run `{prior}` was split into {} shards; name one shard ({}): the \
                         pick-up takes every too-large object of the whole prefix",
                        parts.len(),
                        parts.join(", ")
                    )
                } else {
                    format!(
                        "run `{prior}` was split into {} shards; continue each one that did not finish ({})",
                        parts.len(),
                        parts.join(", ")
                    )
                }));
            } else if only_large {
                // A new run from the beginning taking only what `prior` skipped as too large,
                // behind a fenced resume (docs/plans/multipart-enable.md). It covers the whole
                // prefix, so it is never a shard and is not split. With `failed` too, it also
                // takes the keys that failed in `prior`'s chain.
                let found = throughput::too_large(&linked, &store, &record.id, prior).await?;
                let mut job = found.job.clone();
                job.shard = None;
                picked = Some(found);
                if only.failed {
                    retried =
                        Some(throughput::failed(env, &linked, &store, &record.id, prior).await?);
                }
                Some((job, pigeon_ingest::manifest::fenced(prior)))
            } else {
                let continued =
                    throughput::continuation(&linked, &store, &record.id, prior).await?;
                if continued.0.shard.is_some() && shards > 1 {
                    return Err(bad(
                        "a continued shard keeps its own keys; it cannot be split again",
                    ));
                }
                Some(continued)
            }
        }
        None if only.any() => {
            return Err(bad(
                "only picks up a run's failed or skipped files: pass continue: <that run>",
            ));
        }
        None => None,
    };
    let prefix = match (&continued, prefix) {
        (Some((job, _)), given) => {
            let SourceSpec::S3 { prefix: kept, .. } = &job.source else {
                return Err(bad("the continued run has no S3 source"));
            };
            if given.is_some_and(|given| given != kept) {
                return Err(bad("a continuation keeps the continued run's prefix"));
            }
            Some(kept.as_str())
        }
        (None, given) => given,
    };
    let mut scaleway = None;
    let (approved, pin, creds, listing) = if let Some(name) = args["connection"].as_str() {
        let binding = connections::binding(record, name)?;
        tenant_custody(
            record,
            Some(binding),
            connections::owned_reference(record, name)?.is_some(),
        )
        .map_err(bad)?;
        match binding {
            connections::Binding::Backblaze(binding) => {
                let approved = binding.bind(prefix).map_err(bad)?;
                separate_backup(record, binding)?;
                if let Some(pin) = connections::owned_reference(record, name)? {
                    let listing = connections::owned_sample(
                        env,
                        record,
                        &pin,
                        prefix.unwrap_or(&binding.prefix),
                    )
                    .await?;
                    (approved, Some((pin, true)), String::new(), listing)
                } else {
                    let (pin, keys) = connections::open(env, record, name).await?;
                    let pair = format!("{}:{}", keys.access_key_id, keys.secret_access_key);
                    let listing = sample(&approved, &pair).await?;
                    (approved, Some((pin, false)), pair, listing)
                }
            }
            // `record_host`: never for a shared account tenant (`tenant_custody` refused it).
            connections::Binding::Scaleway(config)
                if scaleway_source::record_host(record, Some("scaleway"), args)
                    == Ok(scaleway_source::RunHost::Container) =>
            {
                // The Container never holds the Scaleway key: the owning Data Worker reads
                // the source on the runner's behalf through a run grant.
                let Some(pin) = connections::owned_reference(record, name)? else {
                    return Err(bad(
                        "A Scaleway connection runs on a Cloudflare Container only with its read key held in the owning account (Use owning account).",
                    ));
                };
                let approved = config.bind(&record.id, prefix).map_err(bad)?;
                let listing =
                    connections::owned_sample(env, record, &pin, prefix.unwrap_or(&config.prefix))
                        .await?;
                scaleway = Some(config);
                (approved, Some((pin, true)), String::new(), listing)
            }
            _ => {
                return Err(bad(
                    "the approved connection is not Backblaze, or Scaleway with host \"cloudflare\"",
                ));
            }
        }
    } else {
        tenant_custody(record, None, false).map_err(bad)?;
        let approved = connection(record)?.bind(prefix).map_err(bad)?;
        let pair = source_keys(record, env).await?;
        let listing = sample(&approved, &pair).await?;
        (approved, None, pair, listing)
    };
    let count = listing.objects.len() as u64;
    let bytes = listing
        .objects
        .iter()
        .fold(0u64, |total, object| total.saturating_add(object.size));
    let sampled =
        json!({ "objects": count, "bytes": bytes, "first_page_only": listing.next.is_some() });
    if count == 0 {
        return Ok(unready(
            vec!["The approved prefix contains no objects.".into()],
            Value::Null,
            sampled,
        ));
    }
    let expected = args["size_bytes"].as_u64();
    if listing.next.is_some() && expected.is_none() {
        return Ok(unready(
            vec!["The sample is truncated. Provide size_bytes for the whole approved prefix, or choose a smaller prefix.".into()],
            Value::Null, sampled,
        ));
    }
    if expected.is_some_and(|total| total < bytes) {
        return Err(bad("size_bytes is below the sampled source size"));
    }
    let (total, objects, extrapolated) = match (&picked, &retried) {
        // Only the skipped objects are read: their count from the report, their bytes from
        // size_bytes or the listed ones scaled to the count; and the failed ones, from their
        // lines.
        (Some(p), _) => (
            expected
                .unwrap_or_else(|| {
                    p.listed_bytes
                        .saturating_mul(p.count)
                        .checked_div(p.listed)
                        .unwrap_or(p.listed_bytes)
                })
                .saturating_add(retried.as_ref().map_or(0, |f| f.bytes)),
            p.count + retried.as_ref().map_or(0, |f| f.keys.len() as u64),
            p.listed < p.count,
        ),
        (None, Some(f)) => (f.bytes.max(1), f.keys.len() as u64, false),
        (None, None) => {
            estimate::totals(count, bytes, listing.next.is_some(), expected, objects_arg)
        }
    };
    let measured = throughput::measured(env, &linked, &store, &record.id, "cloudflare").await;
    let mut estimate =
        throughput::plan_estimate(Host::Cloudflare, total, objects, extrapolated, measured);
    if scaleway.is_some() {
        estimate::read_scaleway_over_internet(&mut estimate);
    }
    estimate::split(&mut estimate, shards);
    let max_minutes = throughput::deadline(Host::Cloudflare, &estimate, None)?;
    let dry_run = match (&continued, args["dry_run"].as_bool()) {
        (Some((job, _)), given) if given.is_some_and(|given| given != job.dry_run) => {
            return Err(bad(
                "a continuation keeps the continued run's dry-run setting",
            ));
        }
        (Some((job, _)), _) => job.dry_run,
        (None, given) => given.unwrap_or(true),
    };
    let mut live = None;
    let scoped = if let Some((pin, owned)) = pin {
        let target = match managed_destination::ready(env, record).await {
            Ok(target) => target,
            Err(error) => {
                return Ok(unready(
                    vec![error.to_string()],
                    to_value(&estimate),
                    sampled,
                ));
            }
        };
        let guarded = match &picked {
            Some(_) if !target.multipart => Err(
                "Large-file uploads are not ready on this Data Worker: bind the multipart \
                 publisher and pass data_ingest_multipart_check first."
                    .to_string(),
            ),
            Some(p) => pigeon_ingest::managed_destination::live_guard(
                dry_run,
                false,
                Some(total),
                total,
                p.over.saturating_add(1),
                true,
                throughput::live_cap(args)?,
            ),
            None => match &retried {
                Some(f) => pigeon_ingest::managed_destination::live_guard(
                    dry_run,
                    false,
                    Some(total),
                    total,
                    f.largest,
                    target.multipart,
                    throughput::live_cap(args)?,
                ),
                None => throughput::live(args, dry_run, &listing, target.multipart)?,
            },
        };
        match guarded {
            Ok(allowed) => live = Some(allowed),
            Err(why) => return Ok(unready(vec![why], to_value(&estimate), sampled)),
        }
        Some((pin, target.review(total, objects, dry_run), owned))
    } else {
        None
    };
    if shards > 1 && scoped.is_none() {
        return Ok(unready(
            vec!["A sharded run needs a named connection, so each shard gets its own share of the run's write grant.".into()],
            to_value(&estimate),
            sampled,
        ));
    }
    let granted = scaleway.is_some();
    let resolved = match ready(
        cap,
        record,
        env,
        approved,
        max_minutes,
        creds,
        scoped,
        granted,
    )
    .await
    {
        Ok(mut resolved) => {
            resolved.execution.shards = shards;
            resolved
        }
        Err(error) => {
            return Ok(unready(
                vec![error.to_string()],
                to_value(&estimate),
                sampled,
            ));
        }
    };
    let source = resolved.source;
    if continued
        .as_ref()
        .is_some_and(|(job, _)| job.source != source)
    {
        return Err(bad(
            "the continued run's source changed; plan a new run instead",
        ));
    }
    let SourceSpec::S3 { bucket, prefix, .. } = &source else {
        return Err(bad("a Container run requires an S3 source"));
    };
    let nonce = pigeon_core::webauthn::random()?;
    let id = format!(
        "{}-{}-{}",
        today(),
        if granted { "scw" } else { "b2" },
        &pigeon_core::sign::hex(nonce.as_bytes())[..32]
    );
    let containers = if shards > 1 {
        format!(
            "Run {shards} Cloudflare standard-4 containers in parallel, one per shard ({} to {}, keys split by the hash of their name), each for at most {max_minutes} minutes, at runner revision {} (which must be built from a revision with sharded runs, docs/plans/ingest-bytes.md; an older runner copies the whole prefix in every shard).",
            shard::run_id(&id, 0),
            shard::run_id(&id, shards - 1),
            resolved.revision
        )
    } else {
        format!(
            "Run one Cloudflare standard-4 container for at most {max_minutes} minutes, at runner revision {}.",
            resolved.revision
        )
    };
    let read = match scaleway {
        Some(config) => format!(
            "Run on a Cloudflare Container, not a Scaleway Instance: read Scaleway Object Storage bucket {bucket} ({}, project {}), prefix {prefix:?}, over the internet. The owning Data Worker lists it and signs one object URL at a time under a run grant; the Container never holds the Scaleway key.",
            config.region, config.project
        ),
        None => format!(
            "Read Backblaze bucket {bucket}, prefix {prefix:?}, with its saved read-only key."
        ),
    };
    let mut lines = vec![read, containers];
    if scaleway.is_some() {
        lines.push(format!(
            "Scaleway bills egress for every byte read: about ${:.2} in this estimate (75 GB a month free, then 0.01 euro a GB; assumed from Scaleway's pricing page). Scratch is 16 GiB, not the Instance's 200 GB: archives too large for it are kept whole, not opened.",
            estimate.egress_usd
        ));
    }
    lines.extend([
        format!(
            "{} in the private {} Data bucket; preserve archive containers, exact duplicates and portable manifests.",
            if dry_run {
                "Record decisions only"
            } else {
                "Write missing content-addressed payloads and provenance"
            },
            resolved.bucket.name
        ),
        format!(
            "Confirm container exit and store the terminal audit in {}.",
            resolved.execution.audit_bucket
        ),
    ]);
    match (&picked, &continued) {
        (Some(p), _) => lines.insert(
            0,
            format!(
                "Pick up the {} objects over {} bytes that run {} skipped (too_large): list the \
                 prefix from the start and pass over every smaller object unread. A runner \
                 image that predates this lists nothing and stops (its resume is fenced).",
                p.count, p.over, p.job.run
            ),
        ),
        (None, Some(_)) if retried.is_some() => {}
        (None, Some((_, resume))) => lines.insert(0, throughput::continue_line(resume)),
        (None, None) => {}
    }
    if let Some(f) = &retried {
        let more = f.total - f.keys.len();
        lines.insert(
            usize::from(picked.is_some()),
            format!(
                "Retry the {} objects ({} listed bytes) that failed in run {} or the runs it \
                 continues ({}) and that no later run took: list the prefix from the start and \
                 take only those keys, passing over the rest unread{}. A runner image that \
                 predates this lists nothing and stops (its resume is fenced).",
                f.keys.len(),
                f.bytes,
                f.job.run,
                f.runs.join(", "),
                if more > 0 {
                    format!(
                        "; {more} more failed objects remain: pick up this run's failures \
                         again after it"
                    )
                } else {
                    String::new()
                }
            ),
        );
    }
    lines.push(if revalidate {
        "Read and hash every object again, even those the index knows unchanged (revalidate)."
            .to_string()
    } else {
        "Record an object unchanged, without reading it, when the index holds a stored \
         sighting of the same key with the same ETag and size (a runner image and Data Worker \
         that predate this read it as before); revalidate: true reads every object."
            .to_string()
    });
    lines.push(throughput::time_line(&estimate));
    if let Some(allowed) = &live {
        lines.extend(allowed.notes.iter().cloned());
    }
    if let Some(reviewed) = &resolved.execution.destination {
        lines.push(format!("Use a Data Worker run grant limited to {} write bytes, {} write attempts and 16 MiB per atomic payload.", reviewed.max_bytes, reviewed.max_objects));
        if shards > 1 {
            let each = shard_review(reviewed, shards);
            lines.push(format!("Split the grant into {shards} shard grants of {} write bytes and {} write attempts each, never more than the approved total; a shard that spends its share stops for a continuation.", each.max_bytes, each.max_objects));
        }
    }
    // A continued shard keeps its shard; a new run is split at start.
    let kept_shard = continued.as_ref().and_then(|(job, _)| job.shard.clone());
    let job = JobSpec {
        run: id,
        instance: record.id.clone(),
        source,
        dest: DestSpec {
            endpoint: hosts::r2_endpoint(&resolved.account.id),
            bucket: resolved.bucket.name,
        },
        dry_run,
        keep_archives: true,
        fingerprints: args["fingerprints"].as_bool().unwrap_or(false),
        limits: Limits::default(),
        threads: throughput::CLOUDFLARE_THREADS,
        commit: resolved.revision,
        max_minutes: Some(max_minutes),
        // Only what the prior run skipped or failed, or (continuing such a run) only that
        // again.
        only_over: if only.any() {
            picked.as_ref().map(|p| p.over)
        } else {
            continued.as_ref().and_then(|(prior, _)| prior.only_over)
        },
        only_keys: if only.any() {
            // A failure recorded before numeric references were decoded (`&#39;` for `'`)
            // names a key no listing gives; match the key as it is now listed.
            retried.as_ref().map(|f| {
                f.keys
                    .iter()
                    .map(|k| pigeon_core::s3::decode_numeric_refs(k))
                    .collect()
            })
        } else {
            continued
                .as_ref()
                .and_then(|(prior, _)| prior.only_keys.clone())
        },
        revalidate: revalidate
            || (!only.any()
                && continued
                    .as_ref()
                    .is_some_and(|(prior, _)| prior.revalidate)),
        resume: continued.map(|(_, resume)| resume),
        skip_over: live.and_then(|allowed| allowed.skip_over),
        shard: kept_shard,
        keys: None,
        transform_links: None,
        reopen_kept_archives: Default::default(),
    };
    Ingest::check_current(env, record).await?;
    let payload = payload(&job, &resolved.execution);
    let kind = pigeon_core::approval::Kind::Other(KIND.into());
    let digest = pigeon_core::approval::payload_digest(&kind, &job.run, &payload);
    let made = directory(env, "approval.create", json!({
        "kind": kind.name(), "subject": job.run, "digest": digest,
        "summary": { "plan": lines, "estimate": estimate, "execution": resolved.execution },
        "payload": payload, "caller_id": caller.user.id, "approver_id": person.id, "pending_ms": PENDING_MS,
    })).await?;
    Ok(json!({
        "applies": true, "missing": [], "plan": lines, "sample": sampled, "estimate": estimate,
        "job": job, "approval": made["record"]["id"], "waits_until_ms": made["record"]["expires_ms"],
        "note": "Pigeon starts the Cloudflare container once after passkey approval. Check approvals_status for the result.",
    }))
}

#[derive(Deserialize, Serialize)]
struct ManagedRun {
    instance: String,
    execution: Execution,
    started_ms: i64,
    deadline_ms: i64,
    terminal: Option<Terminal>,
    audit_status: ExportStatus,
    /// The shard runs of a sharded run (docs/plans/ingest-bytes.md).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shards: Vec<String>,
    /// The sharded run this shard belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    /// When a person asked to stop the run (`data_ingest_stop`), so the runner stopping itself
    /// at its cap reads apart from it (docs/plans/jobs-unified.md). None on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_requested_ms: Option<i64>,
    /// A Scaleway connection's run on the Container (docs/plans/scaleway-on-container.md):
    /// its Jobs audit is a Scaleway ingest's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    scaleway: bool,
}

impl ManagedRun {
    fn kind(&self) -> PipelineKind {
        if self.scaleway {
            PipelineKind::ScalewayIngest
        } else {
            PipelineKind::BackblazeIngest
        }
    }

    /// Whether `terminal` is the runner stopping itself at its cap, not a requested stop.
    fn capped(&self, terminal: &Terminal) -> bool {
        terminal.outcome == Outcome::Cancelled
            && crate::jobs::capped(
                self.started_ms,
                self.deadline_ms,
                terminal.finished_ms,
                self.stop_requested_ms.is_some(),
            )
    }
}

/// What Jobs reads of a managed run (docs/plans/jobs-unified.md): read-only.
pub(crate) async fn facts(
    env: &Env,
    instance: &str,
    run: &str,
    facts: &mut crate::jobs::IngestFacts,
) -> Result<bool> {
    let Some((_, state)) = current_managed(env, instance, run).await? else {
        return Ok(false);
    };
    facts.deadline_ms = Some(state.deadline_ms);
    facts.stop_requested = state.stop_requested_ms.is_some();
    facts.audit_status = Some(state.audit_status);
    facts.shards = state.shards.clone();
    facts.parent = state.parent.clone();
    facts.connection = state
        .execution
        .connection
        .as_ref()
        .map(|pin| pin.name.clone());
    facts.containers = state.execution.shards.max(1);
    facts.managed = true;
    if let Some(terminal) = &state.terminal {
        facts.terminal = Some(crate::jobs::Ended {
            outcome: if state.capped(terminal) {
                "stopped_at_cap".into()
            } else {
                to_value(terminal.outcome)
                    .as_str()
                    .unwrap_or("failed")
                    .into()
            },
            finished_ms: Some(terminal.finished_ms),
            counters: Some(terminal.counters.clone()),
        });
    }
    Ok(true)
}

/// The shard runs of `run`, when it was split.
pub(crate) async fn shard_runs(
    env: &Env,
    instance: &str,
    run: &str,
) -> Result<Option<Vec<String>>> {
    Ok(current_managed(env, instance, run)
        .await?
        .map(|(_, state)| state.shards)
        .filter(|shards| !shards.is_empty()))
}

fn managed_key(run: &str) -> String {
    format!("data-ingest-backblaze:{run}")
}

pub(crate) fn managed(payload: &Value) -> bool {
    payload["adapter"] == ADAPTER
}

pub(crate) async fn start(
    cap: &Ingest,
    cx: &Context<'_>,
    args: &Value,
    approval: &str,
    approved: &Value,
) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("starting needs a known caller"))?;
    let env = cx.env;
    let job: JobSpec = serde_json::from_value(approved["payload"]["job"].clone())?;
    let prior: Execution = serde_json::from_value(approved["payload"]["execution"].clone())?;
    if approved["subject"] != job.run
        || !container_job::valid_run(&job.run)
        || args
            .get("instance")
            .is_some_and(|instance| instance.as_str() != Some(&job.instance))
        || !(5..=24 * 60).contains(&prior.max_minutes)
    {
        return Err(bad("the approved Backblaze run or instance does not match"));
    }
    let person = caller
        .acting_for
        .as_ref()
        .ok_or_else(|| bad("starting needs a linked person"))?;
    crate::membership::require(
        env,
        person,
        Some(&job.instance),
        crate::membership::Role::Operator,
    )
    .await?;
    let record = instances::one(env, &job.instance)
        .await?
        .ok_or_else(|| bad("the approved instance no longer exists"))?;
    let SourceSpec::S3 {
        account: source_account,
        bucket: source_bucket,
        prefix,
        region,
        ..
    } = &job.source
    else {
        return Err(bad("the approved Backblaze run has no source bucket"));
    };
    let approved_binding = prior
        .connection
        .as_ref()
        .map(|pin| connections::binding(&record, &pin.name))
        .transpose()?;
    tenant_custody(
        &record,
        approved_binding,
        prior.owned_source && prior.destination.is_some(),
    )
    .map_err(bad)?;
    let mut scaleway = false;
    let (source, source_keys, scoped) = match (&prior.connection, &prior.destination) {
        (Some(pin), Some(reviewed)) => {
            let source = match connections::binding(&record, &pin.name)? {
                connections::Binding::Backblaze(binding) => {
                    separate_backup(&record, binding)?;
                    binding.bind(Some(prefix)).map_err(bad)?
                }
                // Only a run grant reaches the Container, so only an owned source.
                connections::Binding::Scaleway(config) if prior.owned_source => {
                    scaleway = true;
                    config.bind(&record.id, Some(prefix)).map_err(bad)?
                }
                _ => return Err(bad("the approved connection changed")),
            };
            let owner = connections::owned_reference(&record, &pin.name)?;
            let keys = match (prior.owned_source, owner) {
                (true, Some(owner)) if owner == *pin => {
                    connections::owned_sample(env, &record, pin, prefix).await?;
                    String::new()
                }
                (false, None) => {
                    let keys = connections::open_pinned(env, &record, pin).await?;
                    format!("{}:{}", keys.access_key_id, keys.secret_access_key)
                }
                _ => {
                    return Err(bad(
                        "the approved Backblaze credential custody changed; plan again",
                    ));
                }
            };
            (
                source,
                keys,
                Some((pin.clone(), reviewed.clone(), prior.owned_source)),
            )
        }
        (None, None) if !prior.owned_source => (
            connection(&record)?.bind(Some(prefix)).map_err(bad)?,
            source_keys(&record, env).await?,
            None,
        ),
        _ => return Err(bad("the approved Backblaze destination is incomplete")),
    };
    let mut resolved = ready(
        cap,
        &record,
        env,
        source,
        prior.max_minutes,
        source_keys,
        scoped,
        scaleway,
    )
    .await?;
    resolved.execution.shards = prior.shards;
    if !shard::valid(&job.run, prior.shards) || (prior.shards > 1 && prior.destination.is_none()) {
        return Err(bad("the approved Backblaze shards are invalid; plan again"));
    }
    if resolved.execution != prior
        || resolved.revision != job.commit
        || resolved.source != job.source
        || resolved.bucket.name != job.dest.bucket
        || hosts::r2_endpoint(&resolved.account.id) != job.dest.endpoint
    {
        return Err(bad(
            "the approved Backblaze source, Data destination, audit target or runner changed; plan again",
        ));
    }
    // Confirm the freshly read key still works before spending the approval.
    if !prior.owned_source {
        sample(&job.source, &resolved.source_keys).await?;
    }
    Ingest::check_current(env, &record).await?;
    let kind = pigeon_core::approval::Kind::Other(KIND.into());
    let digest =
        pigeon_core::approval::payload_digest(&kind, &job.run, &payload(&job, &resolved.execution));
    let taken = directory(
        env,
        "approval.take",
        json!({
            "id": approval, "digest": digest, "caller_id": caller.user.id
        }),
    )
    .await?;
    if let Some(why) = taken["refused"].as_str() {
        return Err(bad(format!(
            "the approved Backblaze run does not start: {why}"
        )));
    }
    Ingest::check_current(env, &record).await?;
    r2::put(
        &resolved.account,
        &resolved.bucket,
        &job_key(&job.run),
        "application/json",
        serde_json::to_vec(&job)?,
    )
    .await?;
    let started_ms = now_ms();
    let deadline_ms = started_ms + (prior.max_minutes as i64 * 60_000);
    let parts = shard::jobs(&job, prior.shards);
    let sharded = prior.shards > 1;
    let mut runs = runs_of(env, &job.instance).await?;
    // The parent's record, then each shard's (its own run, status and report).
    for part in std::iter::once(&job).chain(parts.iter().filter(|_| sharded)) {
        if sharded && part.run != job.run {
            r2::put(
                &resolved.account,
                &resolved.bucket,
                &job_key(&part.run),
                "application/json",
                serde_json::to_vec(part)?,
            )
            .await?;
        }
        let record = RunRecord {
            run: part.run.clone(),
            instance: job.instance.clone(),
            host: "cloudflare".into(),
            source: source_account.clone(),
            bucket: source_bucket.clone(),
            region: region.clone(),
            vm: None,
            scaleway_volumes: Vec::new(),
            scaleway: None,
            vm_deleted: false,
            destination: Some(job.dest.clone()),
            data_worker: Some(prior.worker.clone()),
            approval: approval.to_string(),
            commit: job.commit.clone(),
            dry_run: job.dry_run,
            started_ms,
        };
        save_run(env, &record).await?;
        runs.push(part.run.clone());
        let managed = ManagedRun {
            instance: job.instance.clone(),
            execution: prior.clone(),
            started_ms,
            deadline_ms,
            terminal: None,
            audit_status: ExportStatus::Pending,
            shards: if sharded && part.run == job.run {
                parts.iter().map(|p| p.run.clone()).collect()
            } else {
                Vec::new()
            },
            parent: part
                .shard
                .as_ref()
                .map(|s| s.parent.clone())
                .filter(|_| sharded),
            stop_requested_ms: None,
            scaleway,
        };
        keep(
            env,
            &managed_key(&part.run),
            &serde_json::to_string(&managed)?,
        )
        .await?;
    }
    keep(
        env,
        &index_key(&job.instance),
        &serde_json::to_string(&runs)?,
    )
    .await?;
    let owned_source = if prior.owned_source {
        prior.connection.clone()
    } else {
        None
    };
    let mut started = Vec::new();
    for part in &parts {
        let managed_destination = match (&resolved.managed, &prior.destination) {
            (Some(target), Some(reviewed)) => Some(target.issue(
                part,
                started_ms,
                deadline_ms,
                &shard_review(reviewed, prior.shards),
            )?),
            (None, None) => None,
            _ => return Err(bad("the approved Backblaze destination is incomplete")),
        };
        // A Scaleway source: this part's own run grant, issued by the owning Data Worker's
        // key and good until the run's deadline.
        let managed_source = match (&prior.connection, scaleway) {
            (Some(pin), true) => Some(
                connections::owned_runner(env, &record, pin, &prior.worker, part, deadline_ms)
                    .await?,
            ),
            _ => None,
        };
        let body = serde_json::to_value(container_job::Start {
            managed_destination,
            owned_source: owned_source.clone().filter(|_| !scaleway),
            managed_source,
            request: StartRequest {
                job: part.clone(),
                source_keys: resolved.source_keys.clone(),
                dest_keys: resolved.dest_keys.clone(),
            },
            image_revision: Some(job.commit.clone()),
            image: Some(prior.image.clone()),
            deadline_ms: Some(deadline_ms),
            report_to_jobs: true,
        })?;
        let state = match net::data_post(
            &prior.worker,
            protocol::START_PATH,
            &resolved.worker_key,
            now_ms(),
            &body,
        )
        .await
        {
            Ok(_) => "starting",
            Err(_) => "launch_unconfirmed",
        };
        started.push(json!({ "run": part.run, "state": state }));
    }
    let confirmed = started.iter().all(|s| s["state"] == "starting");
    let mut answer = json!({
        "run": job.run, "host": "cloudflare",
        "state": if confirmed { "starting" } else { "launch_unconfirmed" },
    });
    if sharded {
        answer["shards"] = json!(started);
    }
    if !confirmed {
        answer["note"] = json!(
            "A start response was lost or refused. This approval is spent; inspect the run and its Jobs audit before planning another."
        );
    }
    Ok(answer)
}

async fn current_managed(
    env: &Env,
    instance: &str,
    run: &str,
) -> Result<Option<(String, ManagedRun)>> {
    let Some(text) = setting(env, &managed_key(run)).await? else {
        return Ok(None);
    };
    let state: ManagedRun = serde_json::from_str(&text)?;
    Ok((state.instance == instance).then_some((text, state)))
}

async fn replace(env: &Env, run: &str, previous: String, state: &ManagedRun) -> Result<bool> {
    let result = directory(env, "setting.replace", json!({
        "key": managed_key(run), "previous": previous, "value": serde_json::to_string(state)?, "ttl_ms": KEPT_MS,
    })).await?;
    Ok(result.as_bool().unwrap_or_default())
}

pub(crate) async fn status(env: &Env, instance: &str, run: &str) -> Result<Option<Value>> {
    let Some((_, state)) = current_managed(env, instance, run).await? else {
        return Ok(None);
    };
    let mut out = json!({
        "started_ms": state.started_ms, "deadline_ms": state.deadline_ms,
        "terminal": state.terminal, "audit_status": state.audit_status,
    });
    if let Some(parent) = &state.parent {
        out["parent"] = json!(parent);
    }
    if !state.shards.is_empty() {
        let mut shards = Vec::new();
        for part in &state.shards {
            let shard = current_managed(env, instance, part).await?.map(|(_, s)| s);
            shards.push(json!({
                "run": part,
                "terminal": shard.as_ref().and_then(|s| s.terminal.clone()),
            }));
        }
        out["shards"] = json!(shards);
    }
    Ok(Some(out))
}

/// Requests cancellation on the recorded Data Worker. A stopped request and confirmed
/// container exit are distinct until the durable runtime publishes its terminal notice.
pub(crate) async fn stop(env: &Env, instance: &str, run: &str) -> Result<Option<Value>> {
    let Some((previous, mut state)) = current_managed(env, instance, run).await? else {
        return Ok(None);
    };
    if state.terminal.is_some() {
        return Ok(Some(
            json!({ "run": run, "state": "ended", "audit_status": state.audit_status }),
        ));
    }
    // A person's stop, kept so it reads apart from the runner stopping at its cap. A lost
    // race only loses the mark; the stop itself goes ahead.
    if state.stop_requested_ms.is_none() {
        state.stop_requested_ms = Some(now_ms());
        replace(env, run, previous, &state).await?;
    }
    if !state.shards.is_empty() {
        let mut shards = Vec::new();
        for part in &state.shards {
            shards.push(Box::pin(stop(env, instance, part)).await?);
        }
        return Ok(Some(
            json!({ "run": run, "state": "cancel_requested", "shards": shards }),
        ));
    }
    let record = instances::one(env, instance)
        .await?
        .ok_or_else(|| bad("the ingest instance no longer exists"))?;
    let (url, key) = data_store::reach(env, &record).await?;
    if url != state.execution.worker {
        return Err(bad(
            "the Data Worker changed during the run; recover the original Worker before cancelling",
        ));
    }
    net::data_post(
        &url,
        protocol::STOP_PATH,
        &key,
        now_ms(),
        &json!({ "run": run }),
    )
    .await?;
    Ok(Some(json!({
        "run": run, "state": "cancel_requested",
        "note": "Jobs records cancellation after the Cloudflare container is confirmed gone.",
    })))
}

fn pipeline_terminal(terminal: &Terminal, capped: bool) -> PipelineTerminal {
    let elapsed_ms = terminal
        .finished_ms
        .saturating_sub(terminal.started_ms)
        .max(0) as u128;
    let cost = (elapsed_ms * MICROS_PER_HOUR / 3_600_000).min(u128::from(u64::MAX)) as u64;
    let counts = &terminal.counters;
    PipelineTerminal {
        run_id: terminal.run.clone(),
        started_ms: terminal.started_ms as u64,
        finished_ms: terminal.finished_ms as u64,
        outcome: match terminal.outcome {
            Outcome::Succeeded => PipelineOutcome::Succeeded,
            Outcome::Failed => PipelineOutcome::Failed,
            Outcome::Cancelled if capped => PipelineOutcome::StoppedAtCap,
            Outcome::Cancelled => PipelineOutcome::Cancelled,
            Outcome::TimedOut => PipelineOutcome::TimedOut,
        },
        cleanup: Some(Cleanup::Confirmed),
        counts: PipelineCounts {
            examined: counts.files.saturating_add(counts.members),
            stored: counts.uploaded,
            // Unchanged objects are already stored, as duplicates are.
            duplicates: counts.duplicates.saturating_add(counts.unchanged),
            failed: counts.failed,
            bytes_read: counts.bytes_read,
            bytes_written: counts.uploaded_bytes,
            ..PipelineCounts::default()
        },
        estimated_usd_micros: Some(cost),
        reason: None,
    }
}

/// Signed notice from the instance's Data Worker. Only the first terminal record for the approved
/// run is accepted. A repeated notice retries the same content-addressed audit record.
pub async fn callback(env: &Env, host: &str, mut req: Request) -> Result<Response> {
    if req.method() != Method::Post {
        return Response::error("method not allowed", 405);
    }
    let Some(signature) = req.headers().get(protocol::SIGNATURE_HEADER)? else {
        return Response::error("unauthorized", 401);
    };
    let body = req.bytes().await?;
    if body.len() > MAX_CALLBACK_BYTES {
        return Response::error("notice is too large", 413);
    }
    let Ok(notice) = serde_json::from_slice::<TerminalNotice>(&body) else {
        return Response::error("invalid notice", 400);
    };
    let terminal = notice.terminal;
    if !container_job::valid_run(&terminal.run) {
        return Response::error("invalid run", 400);
    }
    let Some((mut previous, mut state)) =
        current_managed(env, &notice.instance, &terminal.run).await?
    else {
        return Response::error("unauthorized", 401);
    };
    let Some(record) = instances::one(env, &notice.instance).await? else {
        return Response::error("unauthorized", 401);
    };
    let Ok((url, key)) = data_store::reach(env, &record).await else {
        return Response::error("unauthorized", 401);
    };
    let now = now_ms();
    if url != state.execution.worker
        || protocol::verify(
            &signature,
            "POST",
            container_job::TERMINAL_PATH,
            &body,
            key.as_bytes(),
            now,
        )
        .is_err()
    {
        return Response::error("unauthorized", 401);
    }
    if terminal.finished_ms < terminal.started_ms
        || terminal.finished_ms > now.saturating_add(protocol::MAX_SKEW_MS)
        || terminal.started_ms < state.started_ms.saturating_sub(protocol::MAX_SKEW_MS)
        || terminal.started_ms > state.deadline_ms
    {
        return Response::error("invalid terminal timestamps", 400);
    }
    if let Some(existing) = state.terminal.as_ref() {
        if existing != &terminal {
            return Response::error("terminal result already recorded", 409);
        }
        if state.audit_status == ExportStatus::Stored {
            return Ok(Response::empty()?.with_status(204));
        }
    } else {
        state.terminal = Some(terminal.clone());
        if !replace(env, &terminal.run, previous, &state).await? {
            return Response::error("retry terminal notice", 503);
        }
        previous = serde_json::to_string(&state)?;
    }
    // A shard's terminal record goes into its run's one audit, written once every shard ended.
    if let Some(parent) = state.parent.clone() {
        return match finish_sharded(env, host, &notice.instance, &parent).await? {
            Some(status) => {
                state.audit_status = status;
                let stored = state.audit_status == ExportStatus::Stored;
                if !replace(env, &terminal.run, previous, &state).await? || !stored {
                    return Response::error("retry terminal audit", 503);
                }
                Ok(Response::empty()?.with_status(204))
            }
            // Other shards still run: the last one to end writes the audit.
            None => Ok(Response::empty()?.with_status(204)),
        };
    }
    state.audit_status = jobs_audit::export_pipeline(
        env,
        host,
        &notice.instance,
        (&state.execution.account, &state.execution.audit_bucket),
        state.kind(),
        &pipeline_terminal(&terminal, state.capped(&terminal)),
    )
    .await;
    let stored = state.audit_status == ExportStatus::Stored;
    if !replace(env, &terminal.run, previous, &state).await? || !stored {
        return Response::error("retry terminal audit", 503);
    }
    Ok(Response::empty()?.with_status(204))
}

/// Once every shard of `parent` has its terminal record: the parent's one terminal record
/// (the shards' combined, docs/plans/ingest-bytes.md) and its Jobs audit, written once
/// (content-addressed, so a repeat writes the same record). None while a shard still runs.
async fn finish_sharded(
    env: &Env,
    host: &str,
    instance: &str,
    parent: &str,
) -> Result<Option<ExportStatus>> {
    let Some((mut previous, mut state)) = current_managed(env, instance, parent).await? else {
        return Err(bad("the sharded run's record is missing"));
    };
    let mut ended = Vec::new();
    for part in &state.shards {
        match current_managed(env, instance, part)
            .await?
            .and_then(|(_, s)| s.terminal)
        {
            Some(terminal) => ended.push(terminal),
            None => return Ok(None),
        }
    }
    let Some(terminal) = shard::combined_terminal(parent, &ended) else {
        return Ok(None);
    };
    if state.terminal.is_none() {
        state.terminal = Some(terminal.clone());
        if !replace(env, parent, previous, &state).await? {
            return Ok(Some(ExportStatus::Pending));
        }
        previous = serde_json::to_string(&state)?;
    }
    let terminal = state.terminal.clone().unwrap_or(terminal);
    if state.audit_status != ExportStatus::Stored {
        state.audit_status = jobs_audit::export_pipeline(
            env,
            host,
            instance,
            (&state.execution.account, &state.execution.audit_bucket),
            state.kind(),
            &pipeline_terminal(&terminal, state.capped(&terminal)),
        )
        .await;
        if !replace(env, parent, previous, &state).await? {
            return Ok(Some(ExportStatus::Pending));
        }
    }
    Ok(Some(state.audit_status))
}
