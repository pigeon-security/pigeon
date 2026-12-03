//! Redacted, terminal runner diagnostics for an approved instance's private R2 bucket.

use pigeon_core::{r2, sign::hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worker::{Env, Error, Result};

use crate::instances::{
    self,
    record::{AccountRef, Instance},
};

const MAX_EVENTS: usize = 32;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    #[default]
    NotConfigured,
    Pending,
    Retrying,
    Stored,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    account: String,
    bucket: String,
}

pub(crate) fn bucket_ok(name: &str) -> bool {
    (3..=63).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// The default audit bucket of `record`: `{store}-audit` when its Data store carries a name of
/// its own (`data_store::overridden`), such as `space-tenant-a-data-audit`; else
/// [`default_bucket`] of its id.
pub fn record_default_bucket(record: &Instance) -> String {
    match crate::data_store::store_override(record) {
        Some(store) => format!("{store}-audit"),
        None => default_bucket(&record.id),
    }
}

/// A stable per-instance default, `{instance}-jobs-audit`; path-style and long IDs include a
/// collision-resistant suffix. A record whose store has its own name uses
/// [`record_default_bucket`].
pub fn default_bucket(instance: &str) -> String {
    const SUFFIX: &str = "-jobs-audit";
    let simple = format!("{instance}{SUFFIX}");
    if bucket_ok(&simple) {
        return simple;
    }
    let slug: String = instance
        .bytes()
        .take(30)
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c as char
            } else {
                '-'
            }
        })
        .collect();
    let digest = hex(&Sha256::digest(instance.as_bytes()));
    format!("jobs-{}-{}{SUFFIX}", slug.trim_matches('-'), &digest[..16])
}

pub(crate) fn configured_bucket(record: &Instance) -> Option<&str> {
    record.capabilities.get("jobs")?.audit_bucket.as_deref()
}

/// The audit bucket a space's ingest keeps its runs' audits in (docs/plans/console-timeline.md,
/// T13: always on with ingest): its configured one, else [`record_default_bucket`]. `None` without
/// ingest, or on a space that is not linked to its own account (home keeps no audit bucket of
/// its own).
pub fn planned_bucket(record: &Instance) -> Option<String> {
    let linked = matches!(
        &record.account,
        AccountRef::Linked {
            account_id: Some(_)
        }
    );
    (linked && record.capabilities.contains_key(crate::ingest::NAME)).then(|| {
        configured_bucket(record)
            .map(str::to_owned)
            .unwrap_or_else(|| record_default_bucket(record))
    })
}

/// The `jobs` entry ingest brings with it when the record has none yet: `{audit_bucket}` with
/// the [`planned_bucket`]. `None` when there is nothing to add.
pub fn with_ingest(record: &Instance) -> Option<Value> {
    if configured_bucket(record).is_some() {
        return None;
    }
    planned_bucket(record).map(|bucket| json!({ "audit_bucket": bucket }))
}

fn setup_target(record: &Instance) -> Result<(Target, r2::Bucket)> {
    let AccountRef::Linked {
        account_id: Some(account),
    } = &record.account
    else {
        return Err(setup_error(
            "Link this instance to its Cloudflare account before configuring Jobs.",
        ));
    };
    let name = configured_bucket(record)
        .map(str::to_owned)
        .unwrap_or_else(|| record_default_bucket(record));
    if !bucket_ok(&name) || record.sites.iter().any(|site| site.bucket == name) {
        return Err(setup_error(
            "Jobs needs a valid private audit bucket dedicated to this instance’s job records.",
        ));
    }
    Ok((
        Target {
            account: account.clone(),
            bucket: name.clone(),
        },
        r2::Bucket {
            name,
            jurisdiction: None,
        },
    ))
}

fn setup_error(message: &str) -> Error {
    Error::RustError(message.into())
}

async fn open_target(
    env: &Env,
    host: &str,
    record: &Instance,
) -> Result<(pigeon_core::Account, r2::Bucket)> {
    let (target, bucket) = setup_target(record)?;
    let account = crate::linked::account_for_bound(env, host, &record.id, &target.account)
        .await
        .map_err(|_| {
            setup_error(
                "Could not open this instance’s Cloudflare link. Check the link in Overview.",
            )
        })?;
    Ok((account, bucket))
}

/// The console may declare an incumbent audit destination before provider setup.
pub(crate) async fn configuration_plan(env: &Env, host: &str, record: &Instance) -> Result<Value> {
    if incumbent_group(env, record).await?.is_some() {
        let (_, bucket) = setup_target(record)?;
        return Ok(json!({"bucket": bucket.name, "action": "after_incumbent_review"}));
    }
    setup_plan(env, host, record).await
}

/// Read-only inspection behind the console's instance operator check.
pub(crate) async fn setup_plan(env: &Env, host: &str, record: &Instance) -> Result<Value> {
    let (account, bucket) = open_target(env, host, record).await?;
    let exists = r2::bucket_exists(&account, &bucket)
        .await
        .map_err(|_| setup_error("Could not check the Jobs audit bucket. Check that the Cloudflare link grants R2 access."))?;
    // In a shared account a tenant creates its own audit bucket, or reuses only the one it
    // already reserved: an existing bucket is never adopted (docs/plans/shared-tenant-ingest.md).
    if let Some(group) = instances::tenancy::group(env, &account.id).await? {
        let owned = group
            .jobs_audit_claim(record, &bucket.name)
            .map_err(|why| setup_error(&why))?;
        if exists && !owned {
            return Err(setup_error(
                "A bucket with this name already exists in the shared account, and this instance does not own it.",
            ));
        }
    }
    if exists {
        require_private(&account, &bucket).await?;
    }
    let link = crate::linked::link(env, &record.id)
        .await
        .ok()
        .flatten()
        .filter(|link| link.account_id == account.id)
        .ok_or_else(|| {
            setup_error("The instance’s Cloudflare link changed. Review setup again.")
        })?;
    Ok(json!({
        "bucket": bucket.name,
        "account_name": link.account_name,
        "action": if exists { "reuse" } else { "create" },
    }))
}

async fn require_private(account: &pigeon_core::Account, bucket: &r2::Bucket) -> Result<()> {
    r2::require_private_bucket(account, bucket).await.map_err(|_| {
        setup_error("Could not verify that the Jobs audit bucket is private. Check the managed public URL, custom domains, and R2 access.")
    })
}

/// Make only the reviewed action. A name taken between preview and creation needs a fresh review.
pub(crate) async fn setup_apply(
    env: &Env,
    host: &str,
    record: &Instance,
    action: &str,
) -> Result<()> {
    let (account, bucket) = open_target(env, host, record).await?;
    if instances::tenancy::account_is_shared(env, &account.id).await? {
        // Reserve the name to this tenant before it is made, so no sibling can claim it.
        let reserved = crate::users::directory(
            env,
            "cf.tenancy.jobs_audit",
            json!({
                "account": account.id, "instance": record.id, "version": record.version,
                "bucket": bucket.name,
            }),
        )
        .await?;
        instances::tenancy::success(reserved)?;
    }
    if action == "create" {
        let made = r2::ensure_bucket(&account, &bucket)
            .await
            .map_err(|_| setup_error("Could not create the private Jobs audit bucket. Review setup again to check whether the bucket now exists."))?;
        if !made.created {
            return Err(setup_error(
                "The audit bucket now exists. Return to setup and review reusing it.",
            ));
        }
    }
    let verified = verify_writable(&account, &bucket).await;
    if action == "create" {
        return verified.map_err(|_| setup_error(
            "The audit bucket was created, but its privacy or write access could not be verified. Check its public access and R2 permissions, then review setup again.",
        ));
    }
    verified
}

async fn verify_writable(account: &pigeon_core::Account, bucket: &r2::Bucket) -> Result<()> {
    require_private(account, bucket).await?;
    let probe = format!("audit/v1/_setup/{}", pigeon_core::webauthn::random()?);
    r2::put(account, bucket, &probe, "application/json", b"{}".to_vec())
        .await
        .map_err(|_| setup_error("Could not verify write access to the Jobs audit bucket. Check that the Cloudflare link grants R2 write access, then review setup again."))?;
    r2::delete(account, bucket, &probe)
        .await
        .map_err(|_| setup_error("Could not remove the empty write probe in the Jobs audit bucket. Check R2 permissions and review setup again."))?;
    Ok(())
}

fn target(record: &Instance) -> Option<Target> {
    let AccountRef::Linked {
        account_id: Some(account),
    } = &record.account
    else {
        return None;
    };
    let bucket = configured_bucket(record)?;
    if !bucket_ok(bucket) {
        return None;
    }
    Some(Target {
        account: account.clone(),
        bucket: bucket.to_owned(),
    })
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    DropletCreate,
    CloudInit,
    PackageInstall,
    ImageBuild,
    VersionCheck,
    Cleanup,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Requested,
    Started,
    Succeeded,
    Failed,
    Uncertain,
    Retrying,
    Cancelled,
    TimedOut,
    Confirmed,
}

#[derive(Deserialize, Serialize)]
struct Event {
    at_ms: u64,
    stage: Stage,
    outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalState {
    Gone,
    Rejected,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Health {
    Pending,
    Started,
    Passed,
    Failed,
    Cancelled,
}

#[derive(Deserialize, Serialize)]
struct Job {
    id: String,
    state: TerminalState,
    health: Health,
    started_ms: u64,
    deadline_ms: u64,
    finished_ms: Option<u64>,
    compute_estimate: Option<ComputeEstimate>,
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize, Serialize)]
struct ComputeEstimate {
    estimated_usd_micros: u64,
    usd_micros_per_hour: u64,
    duration_ms: u64,
    deletion_confirmed: bool,
}

#[derive(Serialize)]
struct Audit<'a> {
    schema_version: u8,
    instance_id: &'a str,
    job_type: &'static str,
    run_id: &'a str,
    provider: &'static str,
    job: &'a Job,
}

pub struct Object {
    pub key: String,
    pub json: Vec<u8>,
}

/// Build a content-addressed diagnostic object from a terminal public snapshot.
/// Only fields declared in the schema above survive serialization.
pub fn diagnostic_object(instance: &str, job: &Value) -> Option<Object> {
    if !(1..=64).contains(&instance.len())
        || instance.matches('/').count() > 1
        || !instance.split('/').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
        || job.get("events").is_some_and(|events| {
            events
                .as_array()
                .is_none_or(|events| events.len() > MAX_EVENTS)
        })
    {
        return None;
    }
    let mut job: Job = serde_json::from_value(job.clone()).ok()?;
    if job.id.len() != 32
        || !job
            .id
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
        || job.deadline_ms <= job.started_ms
        || job
            .finished_ms
            .is_some_and(|finished| finished < job.started_ms)
        || job.events.iter().any(|event| event.at_ms < job.started_ms)
    {
        return None;
    }
    const JOB_TYPE: &str = "digitalocean-runner-check";
    let instance_segment = instance.replace('/', "%2F");
    let prefix = format!(
        "audit/v1/instances/{instance_segment}/jobs/{JOB_TYPE}/{}/terminal",
        job.id
    );
    job.events.sort_by_key(|event| event.at_ms);
    let body = serde_json::to_string(&Audit {
        schema_version: 1,
        instance_id: instance,
        job_type: JOB_TYPE,
        run_id: &job.id,
        provider: "digitalocean",
        job: &job,
    })
    .ok()?;
    let digest = hex(&Sha256::digest(body.as_bytes()));
    Some(Object {
        key: format!("{prefix}/{digest}.json"),
        json: body.into_bytes(),
    })
}

/// Attempt a copy to the approved linked-instance bucket. Failures remain pending for retry;
/// callers persist the health outcome independently. Never routes through a home credential.
pub async fn export(env: &Env, host: &str, instance: &str, public_job: &Value) -> ExportStatus {
    export_object(
        env,
        host,
        instance,
        None,
        diagnostic_object(instance, public_job),
    )
    .await
}

/// Store a pipeline audit only in the account and bucket captured by its approved plan.
pub async fn export_pipeline(
    env: &Env,
    host: &str,
    instance: &str,
    approved_target: (&str, &str),
    kind: pigeon_ingest::audit::PipelineKind,
    terminal: &pigeon_ingest::audit::PipelineTerminal,
) -> ExportStatus {
    let object =
        pigeon_ingest::audit::terminal_object(instance, kind, terminal).map(|object| Object {
            key: object.key,
            json: object.json,
        });
    export_object(env, host, instance, Some(approved_target), object).await
}

async fn export_object(
    env: &Env,
    host: &str,
    instance: &str,
    expected: Option<(&str, &str)>,
    object: Option<Object>,
) -> ExportStatus {
    let approved = match current_target(env, instance).await {
        Ok(Some(target)) => target,
        Ok(None) => return ExportStatus::NotConfigured,
        Err(_) => return ExportStatus::Retrying,
    };
    if expected
        .is_some_and(|(account, bucket)| account != approved.account || bucket != approved.bucket)
    {
        return ExportStatus::Retrying;
    }
    let Some(object) = object else {
        return ExportStatus::Retrying;
    };
    let result = async {
        let linked =
            crate::linked::account_for_bound(env, host, instance, &approved.account).await?;
        let bucket = r2::Bucket {
            name: approved.bucket.clone(),
            jurisdiction: None,
        };
        r2::require_private_bucket(&linked, &bucket).await?;
        if current_target(env, instance).await?.as_ref() != Some(&approved) {
            return Err(worker::Error::RustError(
                "approved audit destination changed".into(),
            ));
        }
        r2::put(
            &linked,
            &bucket,
            &object.key,
            "application/json",
            object.json,
        )
        .await
    }
    .await;
    if result.is_ok() {
        ExportStatus::Stored
    } else {
        ExportStatus::Retrying
    }
}

async fn current_target(env: &Env, instance: &str) -> Result<Option<Target>> {
    let Some(record) = instances::one(env, instance).await? else {
        return Ok(None);
    };
    let Some(target) = target(&record) else {
        return Ok(None);
    };
    if let Some(group) = instances::tenancy::group(env, &target.account).await?
        && group.is_incumbent(instance)
        && !group.incumbent_jobs_writable(
            &record,
            &instances::ledger(env, instance).await?,
            &target.bucket,
        )
    {
        return Err(setup_error(
            "The Jobs audit destination awaits incumbent review or provisioning.",
        ));
    }
    Ok(Some(target))
}

pub(crate) async fn incumbent_group(
    env: &Env,
    record: &Instance,
) -> Result<Option<instances::tenancy::Group>> {
    let Some(account) = instances::tenancy::linked_id(record) else {
        return Ok(None);
    };
    Ok(instances::tenancy::group(env, account)
        .await?
        .filter(|group| group.is_incumbent(&record.id)))
}

pub(crate) async fn incumbent_step(
    account: &pigeon_core::Account,
    group: &instances::tenancy::Group,
    record: &Instance,
    ledger: &instances::plan::Ledger,
) -> Result<Option<instances::plan::Step>> {
    use instances::plan::Step;
    let Some(name) = configured_bucket(record) else {
        return Ok(None);
    };
    if group.legacy_incumbent_jobs_bucket(record, name) {
        return Ok(None);
    }
    let bucket = r2::Bucket {
        name: name.into(),
        jurisdiction: None,
    };
    let exists = r2::bucket_exists(account, &bucket).await?;
    if exists {
        if !group.incumbent_jobs_writable(record, ledger, name) {
            return Ok(Some(Step::Conflict {
                what: "Jobs audit bucket".into(),
                name: name.into(),
                why: "An existing Jobs audit bucket has no matching provisioning receipt.".into(),
            }));
        }
        require_private(account, &bucket).await?;
        return Ok(None);
    }
    Ok(Some(Step::CreateJobsAuditBucket { name: name.into() }))
}

/// What is wrong with Jobs' audit bucket on `record`: it belongs to Jobs on a linked instance
/// with its account id, is a valid R2 bucket name and is no site's bucket.
fn audit_bucket_problems(record: &Instance) -> Vec<crate::console::options::Problem> {
    let Some(bucket) = configured_bucket(record) else {
        return Vec::new();
    };
    let ok = matches!(
        &record.account,
        AccountRef::Linked {
            account_id: Some(_)
        }
    ) && bucket_ok(bucket)
        && !record.sites.iter().any(|site| site.bucket == bucket);
    if ok {
        return Vec::new();
    }
    vec![crate::console::options::Problem {
        capability: crate::catalogue::JOBS.into(),
        path: "audit_bucket".into(),
        message: "The audit bucket belongs only to Jobs on a linked instance and must be a valid \
                  R2 bucket name."
            .into(),
    }]
}

/// Jobs' options (docs/plans/capability-options.md): its audit bucket, the one
/// `app_jobs_audit_plan` reviews; choosing it adds `jobs_audit: create|reuse` to the
/// `instance-put` change, which sets the bucket up before the record is saved.
pub const OPTIONS: crate::console::options::Options = {
    use crate::console::options::{On, Options, Source, Summary, choice_from, hint, optional};
    Options {
        on: On::Entry,
        effect: "",
        summary: &[Summary::Value {
            path: "audit_bucket",
        }],
        settings: &[hint(
            optional(choice_from(
                "audit_bucket",
                "Audit bucket",
                Source::JobsAuditBuckets,
            )),
            "On a linked instance, every job shares one private R2 audit bucket in its Cloudflare \
             account. Pigeon verifies write access before saving.",
        )],
        connections: &[],
        checks: &[],
        rules: &[audit_bucket_problems],
        attention: Some(audit_attention),
    }
};

/// Jobs on a linked instance with no audit bucket: its runs have nowhere private to keep
/// their diagnostics until one is set up. An attention, not a problem: such a record is valid.
fn audit_attention(record: &Instance) -> Option<crate::console::options::Attention> {
    let linked = matches!(record.account, AccountRef::Linked { .. });
    (linked && configured_bucket(record).is_none()).then(|| crate::console::options::Attention {
        tone: "warn".into(),
        text: "Audit setup required".into(),
    })
}
