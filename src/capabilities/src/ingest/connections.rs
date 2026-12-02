//! Named, instance-approved bucket scopes and their independently rotated read credentials.

use pigeon_cloud::{digitalocean_spaces, transport::FetchTransport};
use pigeon_core::{crypto, oauth, s3};
use pigeon_ingest::source_credentials::{self, Bound, Verify};
pub use pigeon_ingest::source_credentials::{Reference as Pin, valid_generation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Method, Result};

use super::probe::{self, Check, Status};

use crate::{
    Context,
    console::write::Write,
    instances::{self, record::Instance},
    users::directory,
};

pub const LIST: &str = "data_ingest_connections";
pub const VERIFY: &str = "data_ingest_connection_verify";
pub const SET_KEY: &str = "data-ingest-connection-key-set";
/// Where [`LIST`] answers, for a connection that may move its key to the owning account, the
/// generation "Use owning account" stages at `source_generations.<name>`.
pub const OWNING_ACCOUNT_GENERATION: &str = "owning_account_generation";
pub(crate) const RESEAL: &str = "data-ingest.bucket.reseal";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
pub enum Binding {
    DigitalOcean(digitalocean_spaces::Binding),
    Backblaze(pigeon_ingest::backblaze::Source),
    Scaleway(super::scaleway_source::Source),
}

impl Binding {
    pub fn provider(&self) -> &'static str {
        match self {
            Self::DigitalOcean(_) => "digitalocean",
            Self::Backblaze(_) => "backblaze",
            Self::Scaleway(_) => "scaleway",
        }
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        match self {
            Self::DigitalOcean(binding) => binding.validate().map_err(str::to_owned),
            Self::Backblaze(binding) => binding.validate().map_err(str::to_owned),
            Self::Scaleway(binding) => binding.validate(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Saved {
    pub scope: String,
    pub sealed: String,
}

pub fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn binding<'a>(record: &'a Instance, name: &str) -> Result<&'a Binding> {
    let found = record
        .capabilities
        .get(super::NAME)
        .filter(|_| super::data_enabled(record))
        .and_then(|settings| settings.connections.get(name))
        .ok_or_else(|| {
            super::bad("This instance has no approved bucket connection with that name.")
        })?;
    found.validate().map_err(super::bad)?;
    Ok(found)
}

/// What is wrong with Data Ingest's bucket connections on `record`, each as `(path, message)`
/// with its path under `data.ingest`: `connections` (the count), `source_generations`,
/// `source_generations.<name>` and `connections.<name>`.
pub fn problems(record: &Instance) -> Vec<(String, String)> {
    let Some(settings) = record.capabilities.get(super::NAME) else {
        return Vec::new();
    };
    let connections = &settings.connections;
    let generations = &settings.source_generations;
    if connections.len() > 32 || generations.len() > 32 {
        return vec![(
            "connections".into(),
            "Data Ingest supports up to 32 named bucket connections.".into(),
        )];
    }
    let mut problems = Vec::new();
    if !generations.is_empty() && owning_account(record).is_none() {
        problems.push((
            "source_generations".into(),
            "Owning-account source keys require a linked account with a standalone Data Worker."
                .into(),
        ));
    }
    for (name, generation) in generations {
        if !valid_generation(generation) || !connections.contains_key(name) {
            problems.push((
                format!("source_generations.{name}"),
                format!("Invalid owning-account source generation for {name}."),
            ));
        }
    }
    problems.extend(connections.iter().filter_map(|(name, binding)| {
        let path = format!("connections.{name}");
        if !valid_name(name) {
            return Some((path, format!("Invalid bucket connection name {name}.")));
        }
        if let Err(error) = binding.validate() {
            return Some((path, format!("{name}: {error}")));
        }
        match binding {
            Binding::DigitalOcean(_) if crate::digitalocean::team(record).is_none() => Some((
                path,
                format!("{name} requires an approved DigitalOcean team."),
            )),
            Binding::Backblaze(source)
                if crate::data_store::settings(record)
                    .and_then(|data| data.backup.as_ref())
                    .is_some_and(|backup| backup.bucket.eq_ignore_ascii_case(&source.bucket)) =>
            {
                Some((
                    path,
                    format!("{name} must use a bucket separate from the Data backup."),
                ))
            }
            _ => None,
        }
    }));
    problems
}

pub(crate) fn key(instance: &str, name: &str) -> String {
    format!("data-ingest-bucket:{instance}:{name}")
}

/// What a saved key may reach: provider, owner (DigitalOcean team or Scaleway project), region,
/// bucket and prefix. The Backblaze runner `runtime` and provenance `name` are not access scope.
struct Access<'a> {
    provider: &'static str,
    owner: Option<&'a str>,
    region: &'a String,
    bucket: &'a String,
    prefix: &'a String,
}

fn access<'a>(record: &'a Instance, name: &str) -> Result<Access<'a>> {
    let binding = binding(record, name)?;
    let (owner, region, bucket, prefix) = match binding {
        Binding::DigitalOcean(source) => (
            Some(
                crate::digitalocean::team(record)
                    .ok_or_else(|| super::bad("Approve a DigitalOcean team first."))?,
            ),
            &source.region,
            &source.bucket,
            &source.prefix,
        ),
        Binding::Backblaze(source) => (None, &source.region, &source.bucket, &source.prefix),
        Binding::Scaleway(source) => (
            Some(source.project.as_str()),
            &source.region,
            &source.bucket,
            &source.prefix,
        ),
    };
    Ok(Access {
        provider: binding.provider(),
        owner,
        region,
        bucket,
        prefix,
    })
}

/// The access-scope fingerprint a saved key is sealed to (its AES-GCM associated data). It covers
/// the instance, its account, the connection name and the access fields only, so re-pinning the
/// runner image keeps the key. See `docs/plans/ingest-key-scope.md`.
pub fn scope(record: &Instance, name: &str) -> Result<String> {
    let access = access(record, name)?;
    Ok(oauth::hash(&serde_json::to_string(&(
        "data-ingest-bucket-v2",
        &record.id,
        &record.account,
        name,
        access.provider,
        access.owner,
        access.region,
        access.bucket,
        access.prefix,
    ))?))
}

/// The retired fingerprint over the whole binding, runtime included.
fn scope_v1(record: &Instance, name: &str, binding: &Binding) -> Result<String> {
    let team = if matches!(binding, Binding::DigitalOcean(_)) {
        Some(
            crate::digitalocean::team(record)
                .ok_or_else(|| super::bad("Approve a DigitalOcean team first."))?,
        )
    } else {
        None
    };
    Ok(oauth::hash(&serde_json::to_string(&(
        "data-ingest-bucket-v1",
        &record.id,
        &record.account,
        name,
        binding,
        team,
    ))?))
}

/// The v1 fingerprints that name this connection's current access scope: its binding as it is
/// and, for Backblaze, the same binding without a runner pin. A key sealed under some other
/// runtime cannot be recognised and must be set again.
fn legacy_scopes(record: &Instance, name: &str) -> Result<Vec<String>> {
    let binding = binding(record, name)?;
    let mut scopes = vec![scope_v1(record, name, binding)?];
    if let Binding::Backblaze(source) = binding
        && source.runtime.is_some()
    {
        let mut bare = source.clone();
        bare.runtime = None;
        scopes.push(scope_v1(record, name, &Binding::Backblaze(bare))?);
    }
    Ok(scopes)
}

/// How a saved key's sealed scope relates to the connection's current access scope.
#[derive(Debug, PartialEq, Eq)]
pub enum Sealed {
    /// Sealed to the current access scope.
    Current,
    /// Sealed under v1 to this same access scope: open it with its old scope, then re-seal.
    Legacy,
    /// Sealed to some other scope: the key must be set again.
    Changed,
}

pub fn sealed(record: &Instance, name: &str, saved_scope: &str) -> Result<Sealed> {
    Ok(if scope(record, name)? == saved_scope {
        Sealed::Current
    } else if legacy_scopes(record, name)?
        .iter()
        .any(|legacy| legacy == saved_scope)
    {
        Sealed::Legacy
    } else {
        Sealed::Changed
    })
}

fn owning_account(record: &Instance) -> Option<&str> {
    let instances::record::AccountRef::Linked {
        account_id: Some(account),
    } = &record.account
    else {
        return None;
    };
    (crate::data_store::placement(record) == crate::catalogue::Placement::OwnWorker)
        .then_some(account.as_str())
}

/// Whether "Use owning account" applies to connection `name`: the instance has an owning
/// account (linked, with a standalone Data Worker) and the connection is not already staged
/// there.
pub fn may_use_owning_account(record: &Instance, name: &str) -> bool {
    owning_account(record).is_some()
        && !record
            .capabilities
            .get(super::NAME)
            .is_some_and(|settings| settings.source_generations.contains_key(name))
}

pub fn uses_owned_credentials(record: &Instance) -> bool {
    record
        .capabilities
        .get(super::NAME)
        .is_some_and(|settings| !settings.source_generations.is_empty())
}

fn owned_binding(record: &Instance, name: &str) -> Result<Option<Bound>> {
    let Some(generation) = record
        .capabilities
        .get(super::NAME)
        .and_then(|settings| settings.source_generations.get(name))
    else {
        return Ok(None);
    };
    let account = owning_account(record)
        .filter(|_| valid_generation(generation))
        .ok_or_else(|| super::bad("The owning-account source reference is invalid."))?;
    let Access {
        provider,
        owner,
        region,
        bucket,
        prefix,
    } = access(record, name)?;
    let reference = Pin {
        name: name.into(),
        scope: oauth::hash(&serde_json::to_string(&(
            "owned-ingest-source-v1",
            &record.id,
            account,
            name,
            provider,
            owner,
            region,
            bucket,
            prefix,
        ))?),
        generation: generation.clone(),
    };
    let slot = source_credentials::slot(&record.id, account, &reference);
    Ok(Some(Bound {
        reference,
        slot,
        provider: provider.into(),
        owner: owner.map(str::to_owned),
        region: region.clone(),
        bucket: bucket.clone(),
        prefix: prefix.clone(),
    }))
}

pub fn owned_reference(record: &Instance, name: &str) -> Result<Option<Pin>> {
    Ok(owned_binding(record, name)?.map(|source| source.reference))
}

pub fn owned_bindings(record: &Instance) -> Result<Vec<Bound>> {
    let Some(settings) = record.capabilities.get(super::NAME) else {
        return Ok(Vec::new());
    };
    settings
        .source_generations
        .keys()
        .filter_map(|name| owned_binding(record, name).transpose())
        .collect()
}

pub(crate) fn owned_bindings_for_account(
    record: &Instance,
    account_id: &str,
) -> Result<Vec<Bound>> {
    let sources = owned_bindings(record)?;
    if !sources.is_empty() && owning_account(record) != Some(account_id) {
        return Err(super::bad(
            "The approved source credentials belong to a different Cloudflare account.",
        ));
    }
    Ok(sources)
}

async fn owned_read(
    env: &Env,
    record: &Instance,
    reference: &Pin,
    prefix: Option<&str>,
) -> Result<String> {
    if owned_reference(record, &reference.name)?.as_ref() != Some(reference) {
        return Err(super::bad(
            "The owning-account source scope or generation changed.",
        ));
    }
    let (url, key) = crate::data_store::reach(env, record).await?;
    let body = serde_json::to_value(Verify {
        instance: record.id.clone(),
        reference: reference.clone(),
        prefix: prefix.map(str::to_owned),
    })?;
    super::net::data_post(
        &url,
        source_credentials::READY_PATH,
        &key,
        super::now_ms(),
        &body,
    )
    .await
}

pub async fn owned_sample(
    env: &Env,
    record: &Instance,
    reference: &Pin,
    prefix: &str,
) -> Result<s3::Listing> {
    let text = owned_read(env, record, reference, Some(prefix)).await?;
    serde_json::from_str(&text)
        .map_err(|_| super::bad("The owning Data Worker returned an invalid source listing."))
}

/// Sample just the supplied keys under the pinned Spaces binding. Missing objects are omitted.
pub async fn owned_key_sample(
    env: &Env,
    record: &Instance,
    pin: &Pin,
    keys: &[String],
) -> Result<s3::Listing> {
    let bound = owned_head_binding(record, pin)?;
    if let Some(code) = keys
        .iter()
        .find_map(|key| source_credentials::scoped_key_refusal(&bound.prefix, key))
    {
        return Err(super::bad(format!("A source key cannot be read ({code}).")));
    }
    let (origin, key) = owned_head_reach(env, record).await?;
    let mut objects = Vec::new();
    let mut rest = keys;
    // Also send the empty batch: this checks the Worker version and bound credential.
    loop {
        let mut count = 0;
        let mut bytes = 2; // Array brackets.
        for name in rest.iter().take(source_credentials::HEAD_SAMPLE_KEYS) {
            // JSON control escapes can use up to six bytes per input byte.
            let encoded = serde_json::to_string(name)?.len() + 1; // Include the comma.
            if bytes + encoded > source_credentials::HEAD_SAMPLE_KEY_JSON {
                break;
            }
            bytes += encoded;
            count += 1;
        }
        let (batch, remaining) = rest.split_at(count);
        objects.extend(owned_head_post(&origin, &key, record, pin, batch).await?);
        if remaining.is_empty() {
            break;
        }
        rest = remaining;
    }
    Ok(s3::Listing {
        objects,
        prefixes: Vec::new(),
        next: None,
    })
}

/// Check exact-key support and the pinned credential without probing the source bucket.
pub async fn owned_key_origin(env: &Env, record: &Instance, pin: &Pin) -> Result<String> {
    owned_head_binding(record, pin)?;
    let (origin, key) = owned_head_reach(env, record).await?;
    owned_head_post(&origin, &key, record, pin, &[]).await?;
    Ok(origin)
}

fn owned_head_binding(record: &Instance, pin: &Pin) -> Result<Bound> {
    owned_binding(record, &pin.name)?
        .filter(|bound| &bound.reference == pin && bound.provider == "digitalocean")
        .ok_or_else(|| super::bad("The owning-account Spaces scope or generation changed."))
}

async fn owned_head_reach(env: &Env, record: &Instance) -> Result<(String, String)> {
    let (origin, key) = crate::data_store::reach(env, record).await?;
    if !pigeon_ingest::managed_destination::valid_origin(&origin) {
        return Err(super::bad("The owning Data Worker's origin is invalid."));
    }
    Ok((origin, key))
}

async fn owned_head_post(
    origin: &str,
    key: &str,
    record: &Instance,
    pin: &Pin,
    batch: &[String],
) -> Result<Vec<s3::Object>> {
    let body = serde_json::to_value(source_credentials::HeadSample {
        instance: record.id.clone(),
        reference: pin.clone(),
        keys: batch.to_vec(),
    })?;
    if body.to_string().len() > source_credentials::REQUEST_MAX {
        return Err(super::bad(
            "The source HEAD batch exceeds its request limit.",
        ));
    }
    let text = super::net::data_post(
        origin,
        source_credentials::HEAD_SAMPLE_PATH,
        key,
        super::now_ms(),
        &body,
    )
    .await
    .map_err(|_| super::bad("The owning Data Worker could not check Spaces HEAD access. Apply its current Data plan and check the source credential."))?;
    let invalid = || super::bad("The owning Data Worker returned an invalid source HEAD sample.");
    let reply: source_credentials::HeadSampleReply<s3::Object> =
        serde_json::from_str(&text).map_err(|_| invalid())?;
    let mut requested = batch.iter();
    if reply.head_version != source_credentials::HEAD_VERSION
        || reply.instance != record.id
        || &reply.reference != pin
        || !reply
            .objects
            .iter()
            .all(|object| requested.any(|key| *key == object.key))
    {
        return Err(invalid());
    }
    Ok(reply.objects)
}

/// Check the source protocol before a provider can issue a paid run approval.
pub async fn owned_origin(env: &Env, record: &Instance, reference: &Pin) -> Result<String> {
    let checked = owned_read(env, record, reference, None).await?;
    let response: Value = serde_json::from_str(&checked)?;
    if response["runner_read"] != 1 || response["read_access"] != true {
        return Err(super::bad(
            "Apply the Data plan with owning-account runner support.",
        ));
    }
    source_origin_url(env, record).await
}

/// The owning Data Worker's HTTPS origin. An exact-key plan probes it by HEAD, not LIST.
pub(super) async fn source_origin_url(env: &Env, record: &Instance) -> Result<String> {
    let (url, _) = crate::data_store::reach(env, record).await?;
    if !pigeon_ingest::managed_destination::valid_origin(&url) {
        return Err(super::bad("The owning Data Worker's origin is invalid."));
    }
    Ok(url)
}

pub async fn owned_runner(
    env: &Env,
    record: &Instance,
    reference: &Pin,
    approved_origin: &str,
    job: &pigeon_ingest::manifest::JobSpec,
    deadline_ms: i64,
) -> Result<source_credentials::RunnerSource> {
    let Some(bound) = owned_binding(record, &reference.name)? else {
        return Err(super::bad("The approved owning-account source changed."));
    };
    let pigeon_ingest::manifest::SourceSpec::S3 {
        endpoint,
        region,
        bucket,
        prefix,
        ..
    } = &job.source
    else {
        return Err(super::bad("The approved owning-account source changed."));
    };
    if &bound.reference != reference
        || bound.endpoint().as_ref() != Some(endpoint)
        || &bound.region != region
        || &bound.bucket != bucket
        || !prefix.starts_with(&bound.prefix)
        || job.instance != record.id
    {
        return Err(super::bad("The approved owning-account source changed."));
    }
    let (origin, key) = crate::data_store::reach(env, record).await?;
    if origin != approved_origin {
        return Err(super::bad("The approved owning Data Worker changed."));
    }
    let now = super::now_ms();
    let grant = source_credentials::RunGrant {
        instance: record.id.clone(),
        run: job.run.clone(),
        reference: reference.clone(),
        prefix: prefix.clone(),
        keys: job.keys.clone(),
        issued_ms: now,
        expires_ms: deadline_ms,
    };
    let grant = source_credentials::issue(&grant, key.as_bytes(), now)
        .ok_or_else(|| super::bad("The approved source grant has expired."))?;
    Ok(source_credentials::RunnerSource { origin, grant })
}

pub(crate) fn generation(saved: &Saved) -> String {
    oauth::hash(&saved.sealed)
}

async fn saved(env: &Env, instance: &str, name: &str) -> Result<Option<Saved>> {
    super::setting(env, &key(instance, name))
        .await?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|_| super::bad("The saved bucket connection is unreadable."))
        })
        .transpose()
}

async fn unseal(sealing: &[u8], saved: &Saved) -> Result<String> {
    let plaintext = crypto::open(sealing, &saved.sealed, saved.scope.as_bytes())
        .await
        .map_err(|_| super::bad("The saved bucket credential could not be opened."))?;
    String::from_utf8(plaintext).map_err(|_| super::bad("The saved bucket credential is invalid."))
}

/// Re-seal a key saved under the v1 whole-binding scope to the access scope it was already bound
/// to. The plaintext is unchanged; the Directory swaps it in only if the instance version and the
/// ciphertext generation are still the ones opened here and the old scope is still a v1 scope of
/// the same access scope. Returns the new saved key.
async fn reseal(
    env: &Env,
    record: &Instance,
    name: &str,
    sealing: &[u8],
    legacy: &Saved,
    pair: &str,
) -> Result<Saved> {
    let scope = scope(record, name)?;
    let sealed = crypto::seal(sealing, pair.as_bytes(), scope.as_bytes()).await?;
    let next = Saved { scope, sealed };
    let updated = directory(
        env,
        RESEAL,
        json!({
            "target": {"instance": record.id, "name": name, "version": record.version,
                "generation": generation(legacy)},
            "value": serde_json::to_string(&next)?,
        }),
    )
    .await?;
    if updated != true {
        return Err(super::bad(
            "The saved bucket credential changed while it was re-sealed. Try again.",
        ));
    }
    Ok(next)
}

/// The saved key of a named connection, opened under its access scope. A key sealed under the
/// v1 scope of this same access scope is re-sealed on first use, which changes its generation, so
/// plans pinned to the old generation must be made again. A named Spaces scope without a saved key
/// may use the legacy instance-wide Spaces key only if the approved binding matches it exactly.
pub async fn open(env: &Env, record: &Instance, name: &str) -> Result<(Pin, s3::Keys)> {
    if owned_reference(record, name)?.is_some() {
        return Err(super::bad(
            "This source is owned by its linked Data Worker. Its provider launch requires owning-account source support.",
        ));
    }
    let binding = binding(record, name)?;
    let scope = scope(record, name)?;
    let (generation, keys) = match saved(env, &record.id, name).await? {
        Some(saved) => match sealed(record, name, &saved.scope)? {
            Sealed::Current => {
                let sealing = crate::linked::sealing_key(env).await?;
                let pair = unseal(&sealing, &saved).await?;
                (generation(&saved), s3::parse_keys(&pair)?)
            }
            Sealed::Legacy => {
                let sealing = crate::linked::sealing_key(env).await?;
                let pair = unseal(&sealing, &saved).await?;
                let keys = s3::parse_keys(&pair)?;
                let next = reseal(env, record, name, &sealing, &saved, &pair).await?;
                (generation(&next), keys)
            }
            Sealed::Changed => {
                return Err(super::bad(
                    "Replace the saved credential for the newly approved bucket scope.",
                ));
            }
        },
        None => {
            let Binding::DigitalOcean(binding) = binding else {
                return Err(super::bad(
                    "Set a credential for the approved bucket connection.",
                ));
            };
            crate::digitalocean::spaces::legacy_credential(record, env, binding)
                .await?
                .ok_or_else(|| {
                    super::bad("Set a read-only Spaces key for the named bucket connection.")
                })?
        }
    };
    Ok((
        Pin {
            name: name.into(),
            scope,
            generation,
        },
        keys,
    ))
}

/// The key a plan or approval pinned, only while its scope and generation are unchanged. A pin
/// taken before the key was re-sealed to its access scope is refused: the plan is made again.
pub async fn open_pinned(env: &Env, record: &Instance, pin: &Pin) -> Result<s3::Keys> {
    let (current, keys) = open(env, record, &pin.name).await?;
    if &current != pin {
        if legacy_scopes(record, &pin.name)?.contains(&pin.scope) {
            return Err(super::bad(
                "The saved bucket credential was re-sealed to its access scope after this plan. Make a new ingest plan.",
            ));
        }
        return Err(super::bad(
            "The bucket scope or credential changed. Make a new ingest plan.",
        ));
    }
    Ok(keys)
}

/// Why an S3-compatible provider refused a listing, for the person: the HTTP status and the
/// provider's own error `Code` (such as `SignatureDoesNotMatch` or `InvalidAccessKeyId`), and a
/// redirect's target region when it names one. Never the key, the bucket listing or the message
/// text, which can echo request details.
pub fn provider_refusal(status: u16, body: &str) -> String {
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let close = format!("</{name}>");
        body.find(&open).and_then(|start| {
            let rest = &body[start + open.len()..];
            rest.find(&close).map(|end| rest[..end].to_string())
        })
    };
    let clean = |v: String| -> Option<String> {
        let v: String = v
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(64)
            .collect();
        (!v.is_empty()).then_some(v)
    };
    let mut out = format!("HTTP {status}");
    if let Some(code) = tag("Code").and_then(clean) {
        out.push_str(": ");
        out.push_str(&code);
    }
    if let Some(region) = tag("Region").and_then(clean) {
        out.push_str(", region ");
        out.push_str(&region);
    }
    out
}

/// The signed S3 listing of at most one object under `prefix` in `bucket` at `base`: the
/// provider's status and body, as they came.
async fn list_once(
    base: String,
    region: &str,
    bucket: &str,
    prefix: &str,
    keys: &s3::Keys,
) -> Result<(u16, String)> {
    let endpoint = s3::Endpoint {
        base,
        region: region.to_string(),
    };
    let query = s3::list_objects_query(Some(prefix).filter(|p| !p.is_empty()), None, 1, None);
    let path = s3::object_path(bucket, "");
    let date = s3::amz_date(worker::js_sys::Date::now());
    let signed = s3::sign(
        "GET",
        &endpoint,
        &path,
        &query,
        &[],
        s3::EMPTY_SHA256,
        keys,
        &date,
    );
    let headers: Vec<_> = signed
        .iter()
        .filter(|(name, _)| name.as_str() != "host")
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect();
    let query = query
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                s3::uri_encode(key, true),
                s3::uri_encode(value, true)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("{}{path}?{query}", endpoint.base);
    super::net::http(Method::Get, &url, &headers, None).await
}

/// `b2_authorize_account` with `keys`: Backblaze's status and body, as they came.
async fn b2_authorize(keys: &s3::Keys) -> Result<(u16, String)> {
    let basic = pigeon_core::git::base64(
        format!("{}:{}", keys.access_key_id, keys.secret_access_key).as_bytes(),
    );
    super::net::http(
        Method::Get,
        probe::B2_AUTHORIZE,
        &[("authorization", format!("Basic {basic}"))],
        None,
    )
    .await
}

/// What the provider says of `keys` for connection `name`: for Backblaze its authorization and
/// the key's scope, for DigitalOcean with the team's token the key's grant, and for every
/// provider a bounded read of the approved prefix. `exact`: the key must be limited to exactly
/// the connection (one kept in the owning account). Each refusal is a failed check carrying the
/// provider's own answer; nothing is stored.
pub(crate) async fn provider_checks(
    env: &Env,
    record: &Instance,
    name: &str,
    keys: &s3::Keys,
    exact: bool,
) -> Result<Vec<Check>> {
    let binding = binding(record, name)?;
    let mut checks = Vec::new();
    let mut key_bucket = None;
    let (base, region, bucket, prefix, provider) = match binding {
        Binding::DigitalOcean(b) => {
            // With the team's token, DigitalOcean's own check also proves the key is read-only
            // and scoped to the bucket. Without one (a key kept in the owning account needs
            // none), the bounded listing below proves it reads the approved prefix.
            if let Some(team) = crate::digitalocean::team(record)
                && let Ok(pat) = crate::digitalocean::open_pat(record, env).await
            {
                let granted = digitalocean_spaces::probe(
                    &FetchTransport,
                    team,
                    &pat,
                    b,
                    keys,
                    super::now_ms(),
                )
                .await;
                checks.push(probe::from_result(
                    "grant",
                    "Spaces key grant",
                    granted,
                    &format!(
                        "DigitalOcean says the key may only read the bucket {}.",
                        b.bucket
                    ),
                    "DigitalOcean could not verify the key as read-only for the approved bucket.",
                ));
            }
            (
                format!("https://{}.digitaloceanspaces.com", b.region),
                &b.region,
                &b.bucket,
                &b.prefix,
                "DigitalOcean Spaces",
            )
        }
        Binding::Backblaze(b) => {
            let base = format!("https://s3.{}.backblazeb2.com", b.region);
            let Ok((status, body)) = b2_authorize(keys).await else {
                checks.push(probe::unreachable(
                    "authorize",
                    "b2_authorize_account",
                    "Backblaze",
                ));
                return Ok(checks);
            };
            let (found, scope) =
                probe::b2_authorize(status, &body, &base, &b.bucket, &b.prefix, exact);
            checks.extend(found);
            let Some(scope) = scope else {
                checks.push(probe::skipped(
                    "read-prefix",
                    "Read the approved bucket prefix",
                    "Backblaze did not authorize the key.",
                ));
                return Ok(checks);
            };
            key_bucket = scope.bucket;
            (base, &b.region, &b.bucket, &b.prefix, "Backblaze")
        }
        Binding::Scaleway(b) => (
            format!("https://s3.{}.scw.cloud", b.region),
            &b.region,
            &b.bucket,
            &b.prefix,
            "Scaleway",
        ),
    };
    checks.push(match list_once(base, region, bucket, prefix, keys).await {
        Ok((status, body)) => probe::read_prefix(
            provider,
            status,
            &body,
            bucket,
            prefix,
            key_bucket.as_deref(),
        ),
        Err(_) => probe::unreachable("read-prefix", "Read the approved bucket prefix", provider),
    });
    Ok(checks)
}

/// The provider checks of a saved key, refused at the first failure, for the verify read.
async fn probe_saved(env: &Env, record: &Instance, name: &str, keys: &s3::Keys) -> Result<()> {
    probe::refuse(&provider_checks(env, record, name, keys, false).await?)
}

/// Where a checked key will be kept, as the `slot` check: the owning account's staged slot
/// (the instance's own in a shared account, with a link that may write the Secrets Store), or
/// sealed by pigeon. A shared account tenant's Backblaze key belongs in the owning account
/// (docs/plans/shared-tenant-backblaze.md): `make` refuses one that is not staged there, while
/// a probe warns, since the card's own record change may stage it first (A5).
async fn slot_check(
    env: &Env,
    record: &Instance,
    name: &str,
    staged: Option<&Bound>,
    make: bool,
) -> Result<Check> {
    const LABEL: &str = "Where it is kept";
    if let Some(source) = staged {
        let slot = format!("slot: {}", source.slot);
        if let Err(e) = crate::instances::tenancy::require_secret(env, record, &source.slot).await {
            return Ok(Check::new("slot", LABEL, Status::Fail, e.to_string()).code(slot));
        }
        let refusal = match crate::linked::link(env, &record.id).await? {
            None => Some(format!(
                "{} is not linked, so pigeon cannot write its Secrets Store. Link it first.",
                record.id
            )),
            Some(l) => crate::linked::capability_refusal(&record.id, "secrets", l.scope.as_deref()),
        };
        let check = match refusal {
            Some(why) => Check::new("slot", LABEL, Status::Fail, why),
            None => Check::new(
                "slot",
                LABEL,
                Status::Ok,
                format!(
                    "Stored as {} in {}'s own Secrets Store; the link may write it.",
                    source.slot, record.id
                ),
            ),
        };
        return Ok(check.code(slot));
    }
    Ok(owning_account_check(
        record.shared_sites && matches!(binding(record, name)?, Binding::Backblaze(_)),
        make,
    ))
}

/// The `slot` check of a key pigeon would keep itself: fine, unless the instance must keep it
/// in the owning account (`owning_required`: a shared account tenant's Backblaze connection).
/// Then a probe warns, since a card's record change may set "Use owning account" before the
/// key is stored (A5), and the write itself (`make`) fails.
pub fn owning_account_check(owning_required: bool, make: bool) -> Check {
    const LABEL: &str = "Where it is kept";
    match (owning_required, make) {
        (false, _) => Check::new(
            "slot",
            LABEL,
            Status::Ok,
            "Sealed by pigeon, bound to this connection's bucket and prefix.",
        ),
        (true, false) => Check::new(
            "slot",
            LABEL,
            Status::Warn,
            "This key must be kept in the owning account; this card's record change sets that first.",
        ),
        (true, true) => Check::new(
            "slot",
            LABEL,
            Status::Fail,
            "This key must be kept in the owning account: approve the record change that sets \
             \u{201c}Use owning account\u{201d} for this connection first.",
        ),
    }
}

pub(super) async fn listings(env: &Env, record: &Instance) -> Result<Value> {
    let Some(config) = record
        .capabilities
        .get(super::NAME)
        .filter(|_| super::data_enabled(record))
    else {
        return Err(super::bad("Enable Data Ingest on this instance first."));
    };
    let mut result = Vec::new();
    for (name, binding) in &config.connections {
        if let Some(source) = owned_binding(record, name)? {
            result.push(json!({
                "name": name, "binding": binding, "state": "owning_account",
                "generation": source.reference.generation, "slot": source.slot,
            }));
            continue;
        }
        let stored = saved(env, &record.id, name).await?;
        let state = match &stored {
            Some(saved) => match sealed(record, name, &saved.scope)? {
                Sealed::Current => "configured",
                // Opens as is; re-sealed to its access scope on first use.
                Sealed::Legacy => "configured",
                Sealed::Changed => "scope_changed",
            },
            None if matches!(binding, Binding::DigitalOcean(b) if crate::digitalocean::spaces::legacy_generation(record, env, b).await?.is_some()) => {
                "legacy_spaces_key"
            }
            None => "missing",
        };
        let mut entry = json!({
            "name": name, "binding": binding, "state": state, "generation": stored.as_ref().map(generation),
            "reseal_pending": stored.as_ref().is_some_and(|saved| sealed(record, name, &saved.scope).ok() == Some(Sealed::Legacy)),
        });
        // A fresh generation for "Use owning account" to stage, as the console once drew it:
        // 32 random bytes, URL-safe. Nothing is kept until the record that names it is saved.
        if may_use_owning_account(record, name) {
            entry[OWNING_ACCOUNT_GENERATION] = json!(pigeon_core::webauthn::random()?);
        }
        result.push(entry);
    }
    Ok(json!({"instance": record.id, "version": record.version, "connections": result}))
}

pub(super) async fn verify(env: &Env, record: &Instance, name: &str) -> Result<Value> {
    if let Some(reference) = owned_reference(record, name)? {
        let text = owned_read(env, record, &reference, None).await?;
        return Ok(serde_json::from_str(&text)?);
    }
    let (pin, keys) = open(env, record, name).await?;
    probe_saved(env, record, name, &keys).await?;
    Ok(
        json!({"instance": record.id, "connection": name, "generation": pin.generation, "verified": true}),
    )
}

async fn checked_target(env: &Env, target: &Value) -> Result<(Instance, String, String)> {
    let instance = super::arg(target, "instance")?;
    let name = super::arg(target, "name")?;
    let record = instances::one(env, instance)
        .await?
        .filter(|record| target["version"].as_u64() == Some(record.version))
        .ok_or_else(|| super::bad("The approved instance changed. Review the connection again."))?;
    // Kept in the owning account: the write stores it in the staged slot there, so the
    // generation it was reviewed against is the staged one.
    if let Some(reference) = owned_reference(&record, name)? {
        if target["generation"].as_str() != Some(reference.generation.as_str()) {
            return Err(super::bad(
                "The staged source generation changed. Refresh the connection and try again.",
            ));
        }
        return Ok((record, name.into(), String::new()));
    }
    let scope = scope(&record, name)?;
    let previous = saved(env, instance, name).await?.as_ref().map(generation);
    if previous.as_deref() != target["generation"].as_str() {
        return Err(super::bad(
            "The bucket credential changed. Refresh the connection and try again.",
        ));
    }
    Ok((record, name.into(), scope))
}

pub(super) async fn check_write(cx: &Context<'_>, write: &Write<'_>) -> Result<Value> {
    let (record, name, _) = checked_target(cx.env, &write.target).await?;
    Ok(json!({"connection": binding(&record, &name)?}))
}

/// The record a key write is reviewed against, for a probe: the target's own version, or, in
/// a card whose record change comes first and stages this connection in the owning account
/// ("Use owning account", A5), the version that change makes (one on), not staged yet.
enum Reviewed {
    Current(Instance, String),
    StagedByCard(Instance, String),
}

async fn reviewed(env: &Env, target: &Value) -> std::result::Result<Reviewed, Check> {
    const LABEL: &str = "Connection";
    let fail = |e: Error| Check::new("connection", LABEL, Status::Fail, e.to_string());
    let instance = super::arg(target, "instance").map_err(fail)?;
    let name = super::arg(target, "name").map_err(fail)?;
    let record = instances::one(env, instance)
        .await
        .map_err(fail)?
        .ok_or_else(|| fail(super::bad("There is no approved instance.")))?;
    let version = target["version"].as_u64();
    if version == Some(record.version + 1) && may_use_owning_account(&record, name) {
        return Ok(Reviewed::StagedByCard(record, name.into()));
    }
    checked_target(env, target)
        .await
        .map(|(record, name, _)| Reviewed::Current(record, name))
        .map_err(fail)
}

/// `write_probe` of `data-ingest-connection-key-set`: the key's format, what the provider says
/// of it ([`provider_checks`]), and where it will be kept ([`slot_check`]). Stores nothing.
pub(super) async fn probe_write(cx: &Context<'_>, write: &Write<'_>) -> Result<Value> {
    let (record, name, staged_by_card) = match reviewed(cx.env, &write.target).await {
        Ok(Reviewed::Current(record, name)) => (record, name, false),
        Ok(Reviewed::StagedByCard(record, name)) => (record, name, true),
        Err(check) => return Ok(probe::answer(vec![check])),
    };
    let (format, keys) = probe::pair(write.change["value"].as_str().unwrap_or_default(), 1024);
    let Some(keys) = keys else {
        return Ok(probe::answer(vec![format]));
    };
    let owned = owned_binding(&record, &name)?;
    let exact = staged_by_card || owned.is_some();
    let mut checks = vec![format];
    checks.extend(provider_checks(cx.env, &record, &name, &keys, exact).await?);
    checks.push(if staged_by_card {
        let shared_backblaze =
            record.shared_sites && matches!(binding(&record, &name)?, Binding::Backblaze(_));
        if shared_backblaze {
            owning_account_check(true, false)
        } else {
            Check::new(
                "slot",
                "Where it is kept",
                Status::Ok,
                "In the owning account's Secrets Store, once this card's record change stages its slot.",
            )
        }
    } else {
        slot_check(cx.env, &record, &name, owned.as_ref(), false).await?
    });
    Ok(probe::answer(checks))
}

/// `write_make` of `data-ingest-connection-key-set`: the same checks as [`probe_write`], for
/// the record exactly as approved, refused at the first failure; then the key is stored.
pub(super) async fn save(cx: &Context<'_>, write: &Write<'_>) -> Result<Value> {
    let (record, name, scope) = checked_target(cx.env, &write.target).await?;
    let pair = super::arg(&write.change, "value")?;
    let (format, keys) = probe::pair(pair, 1024);
    probe::refuse(std::slice::from_ref(&format))?;
    let keys = keys.ok_or_else(|| super::bad("The key is not ACCESS_KEY_ID:SECRET."))?;
    let owned = owned_binding(&record, &name)?;
    let mut checks = provider_checks(cx.env, &record, &name, &keys, owned.is_some()).await?;
    checks.push(slot_check(cx.env, &record, &name, owned.as_ref(), true).await?);
    probe::refuse(&checks)?;
    if let Some(source) = owned {
        return store_owned(cx, &record, &name, &source, pair).await;
    }
    let sealing = crate::linked::sealing_key(cx.env).await?;
    let sealed = crypto::seal(&sealing, pair.as_bytes(), scope.as_bytes()).await?;
    let value = serde_json::to_string(&Saved { scope, sealed })?;
    let updated = directory(
        cx.env,
        "data-ingest.bucket.put",
        json!({
            "target": write.target, "value": value,
        }),
    )
    .await?;
    if updated != true {
        return Err(super::bad(
            "The approved scope or credential changed while verifying. Try again.",
        ));
    }
    Ok(json!({"instance": record.id, "connection": name, "verified": true}))
}

/// Stores a checked read key in its staged slot in the owning account's Secrets Store (Workers
/// scope), creating the secret or replacing its value: the person need not open the Cloudflare
/// dashboard. The Data plan then binds the slot; nothing here changes the record.
async fn store_owned(
    cx: &Context<'_>,
    record: &Instance,
    name: &str,
    source: &Bound,
    pair: &str,
) -> Result<Value> {
    crate::instances::tenancy::require_secret(cx.env, record, &source.slot).await?;
    let host = cx.env.var("PLATFORM_HOST")?.to_string();
    let mut account =
        crate::linked::account_for_capability(cx.env, &host, &record.id, "secrets").await?;
    if owning_account(record) != Some(account.id.as_str()) {
        return Err(super::bad(
            "The linked account differs from the instance's owning account.",
        ));
    }
    account.secrets_store = crate::secrets::linked_store(&account)
        .await?
        .ok_or_else(|| super::bad("Create a Secrets Store in the owning account first."))?;
    instances::tenancy::secret_write::put(
        cx.env,
        record,
        &account,
        &source.slot,
        pair,
        &format!("pigeon ingest read key: {name}"),
    )
    .await?;
    Ok(json!({
        "instance": record.id, "connection": name, "slot": source.slot, "verified": true,
        "stored": "owning_account", "next": "Review and apply the Data plan to bind the slot.",
    }))
}
