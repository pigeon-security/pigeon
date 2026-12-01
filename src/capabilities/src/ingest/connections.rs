//! Named, instance-approved bucket scopes and their independently rotated read credentials.

use pigeon_cloud::{digitalocean_spaces, transport::FetchTransport};
use pigeon_core::{crypto, oauth, s3};
use pigeon_ingest::source_credentials::{self, Bound, Verify};
pub use pigeon_ingest::source_credentials::{Reference as Pin, valid_generation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Method, Result};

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

/// Check the source protocol before a provider can issue a paid run approval.
pub async fn owned_origin(env: &Env, record: &Instance, reference: &Pin) -> Result<String> {
    let checked = owned_read(env, record, reference, None).await?;
    let response: Value = serde_json::from_str(&checked)?;
    if response["runner_read"] != 1 || response["read_access"] != true {
        return Err(super::bad(
            "Apply the Data plan with owning-account runner support.",
        ));
    }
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

async fn probe(env: &Env, record: &Instance, binding: &Binding, keys: &s3::Keys) -> Result<()> {
    let (endpoint, region, bucket, prefix) = match binding {
        // With the team's token, DigitalOcean's own check also proves the key is read-only and
        // scoped to the bucket. Without one (a key kept in the owning account needs none), a
        // bounded listing proves it reads the approved prefix, as for the other providers.
        Binding::DigitalOcean(binding)
            if crate::digitalocean::team(record).is_some()
                && crate::digitalocean::open_pat(record, env).await.is_ok() =>
        {
            let team = crate::digitalocean::team(record)
                .ok_or_else(|| super::bad("Approve a DigitalOcean team first."))?;
            let pat = crate::digitalocean::open_pat(record, env).await?;
            return digitalocean_spaces::probe(
                &FetchTransport,
                team,
                &pat,
                binding,
                keys,
                super::now_ms(),
            )
            .await
            .map_err(|_| {
                super::bad("DigitalOcean could not verify the bucket-scoped read-only key.")
            });
        }
        Binding::DigitalOcean(binding) => (
            format!("https://{}.digitaloceanspaces.com", binding.region),
            &binding.region,
            &binding.bucket,
            &binding.prefix,
        ),
        Binding::Backblaze(binding) => (
            format!("https://s3.{}.backblazeb2.com", binding.region),
            &binding.region,
            &binding.bucket,
            &binding.prefix,
        ),
        Binding::Scaleway(binding) => (
            format!("https://s3.{}.scw.cloud", binding.region),
            &binding.region,
            &binding.bucket,
            &binding.prefix,
        ),
    };
    let endpoint = s3::Endpoint {
        base: endpoint,
        region: region.clone(),
    };
    let query = s3::list_objects_query(
        Some(prefix.as_str()).filter(|p| !p.is_empty()),
        None,
        1,
        None,
    );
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
    let (status, body) = super::net::http(Method::Get, &url, &headers, None)
        .await
        .map_err(|_| super::bad("The provider could not be reached."))?;
    if status != 200 {
        return Err(super::bad(&format!(
            "The provider did not allow a read of the approved bucket prefix ({}).",
            provider_refusal(status, &body)
        )));
    }
    s3::parse_list_objects(&body)
        .map_err(|_| super::bad("The provider returned an invalid bucket listing."))?;
    Ok(())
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
    probe(env, record, binding(record, name)?, &keys).await?;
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

pub(super) async fn save(cx: &Context<'_>, write: &Write<'_>) -> Result<Value> {
    let (record, name, scope) = checked_target(cx.env, &write.target).await?;
    let pair = super::arg(&write.change, "value")?;
    if pair.len() > 1024 || pair.chars().any(char::is_control) {
        return Err(super::bad(
            "Supply the bucket credential as ACCESS_KEY_ID:SECRET_ACCESS_KEY.",
        ));
    }
    let keys = s3::parse_keys(pair)?;
    probe(cx.env, &record, binding(&record, &name)?, &keys).await?;
    if let Some(source) = owned_binding(&record, &name)? {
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
    let writer = pigeon_core::secrets_store::Writer::open(&account).await?;
    let put = writer
        .put_scoped(
            &source.slot,
            pair,
            &format!("pigeon ingest read key: {name}"),
            &["workers"],
        )
        .await;
    writer.finish(put).await?;
    Ok(json!({
        "instance": record.id, "connection": name, "slot": source.slot, "verified": true,
        "stored": "owning_account", "next": "Review and apply the Data plan to bind the slot.",
    }))
}
