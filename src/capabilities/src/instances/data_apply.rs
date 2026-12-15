//! What the data store's and email's plan steps (`data_plan`) read and do in the account,
//! through Cloudflare's REST API with one short-lived token. Nothing here decides: the steps
//! come from `data_plan::data_steps`, approved by the person's passkey, and only those run.
//!
//! The home instance's token is of purpose [`PURPOSE`] (`data_home`), minted for one plan or
//! one apply and revoked after. Unlike `instance_home` it holds Workers-scripts write, used for
//! the data store's own Worker alone (`data_plan::data_refusal`). None of these calls has run
//! against Cloudflare yet (docs/plans/email.md, Log).
//!
//! A linked instance's data steps use its link's token instead (docs/plans/linked-data.md),
//! never a minted one: the same observe and apply, with [`upload_inline`] for a store that runs
//! inline in the instance's own Worker.

use std::future::Future;

use pigeon_core::Account;
// Every call here uses a `data_home` token minted moments before, which some services (D1 among
// them) refuse with 401 until it reaches them: `call_fresh` retries those.
use pigeon_core::cloudflare::{call_fresh as call, call_raw};
use pigeon_core::tokens::{Policy, Scope};
use pigeon_ingest::datastore;
use pigeon_ingest::index::Statement;
use serde_json::{Value, json};
use worker::{Env, Error, Method, Result};

use super::data_ingest_runtime;
use super::data_plan::{self, Artifact, DnsRecord, SeenData, SeenDestination, SeenEmailRule};
use super::home::Minter;
use super::plan::{self, Ledger, Step};
use super::record::Instance;
use crate::users::directory;

/// The credential purpose of the home instance's data steps, in
/// [`crate::split::purpose_permissions`], minted by core alone.
pub const PURPOSE: &str = "data_home";
/// The name the token is minted under.
const TOKEN_PURPOSE: &str = "data-home";
/// How long it lives, in seconds, if revoking it fails.
const TTL_SECS: u64 = 900;

pub(super) fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// Whether permission `name` is the zone's (DNS, Email Routing rules, zone settings) rather
/// than the account's.
fn zone_wide(name: &str) -> bool {
    name.starts_with("DNS") || name.starts_with("Email Routing Rules") || name.starts_with("Zone")
}

/// The token's policies from `permissions` (what [`PURPOSE`] brings): the zone's on zone
/// `zone_id` alone, the rest on the account. Refuses a purpose that is missing or empty.
pub fn policies(
    permissions: Option<&[&str]>,
    zone_id: &str,
) -> std::result::Result<Vec<Policy>, String> {
    let Some(permissions) = permissions.filter(|p| !p.is_empty()) else {
        return Err(format!(
            "`{PURPOSE}` is not a credential purpose of this platform yet; nothing was changed"
        ));
    };
    if zone_id.is_empty() {
        return Err("the email domain's zone was not found in the account".into());
    }
    let account: Vec<&str> = permissions
        .iter()
        .copied()
        .filter(|p| !zone_wide(p))
        .collect();
    let zone: Vec<&str> = permissions
        .iter()
        .copied()
        .filter(|p| zone_wide(p))
        .collect();
    let mut out = vec![Policy::new(Scope::Account, &account)];
    if !zone.is_empty() {
        out.push(Policy::new(Scope::Zones(vec![zone_id.to_string()]), &zone));
    }
    Ok(out)
}

/// Runs `work` with a [`PURPOSE`] token minted by `minter`, then revokes it,
/// whether `work` succeeded or not.
pub async fn with_token<M, F, Fut, T>(minter: &M, zone_id: &str, work: F) -> Result<T>
where
    M: Minter,
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let policies = policies(crate::split::purpose_permissions(PURPOSE), zone_id).map_err(bad)?;
    let (id, value) = minter
        .mint(TOKEN_PURPOSE, policies, TTL_SECS)
        .await
        .map_err(|e| bad(format!("the parent token could not mint `{PURPOSE}` ({e})")))?;
    let result = work(value).await;
    let revoked = minter.revoke(&id).await;
    let value = result?;
    revoked.map_err(|e| {
        bad(format!(
            "the work was done, but the `{PURPOSE}` token was not revoked ({e}); it expires on \
             its own within {TTL_SECS} s"
        ))
    })?;
    Ok(value)
}

/// Whether an API error says the thing is not there.
fn missing(e: &Error) -> bool {
    let t = e.to_string();
    t.contains(": 404:") || pigeon_core::workers::is_not_found(&t)
}

/// `Ok(Some(v))`, `Ok(None)` when not there, or the error.
pub(super) async fn get(token: &str, path: &str) -> Result<Option<Value>> {
    match call(token, Method::Get, path, None).await {
        Ok(v) => Ok(Some(v)),
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The id of the zone named `domain` in `account_id`.
pub async fn zone_id(token: &str, account_id: &str, domain: &str) -> Result<Option<String>> {
    let zones = call(
        token,
        Method::Get,
        &format!("/zones?name={domain}&account.id={account_id}"),
        None,
    )
    .await?;
    Ok(zones
        .as_array()
        .and_then(|z| z.first())
        .and_then(|z| z["id"].as_str())
        .map(str::to_string))
}

/// The account's D1 database `db`, for [`datastore::d1_paced`]: its pauses are the runtime's timer.
struct AccountD1<'a> {
    token: &'a str,
    account_id: &'a str,
    db: &'a str,
    deadline_ms: Option<f64>,
}

// Finish well within the one-hour dedicated account reservation, even if every batch
// hits backoff. The main-D1 interlock's release queries do not use this deadline.
const MAINTENANCE_BUDGET_MS: f64 = 15.0 * 60.0 * 1_000.0;

impl datastore::PacedD1 for AccountD1<'_> {
    async fn query(&self, s: &Statement) -> std::result::Result<Vec<Value>, String> {
        if self
            .deadline_ms
            .is_some_and(|deadline| worker::js_sys::Date::now() >= deadline)
        {
            return Err(
                "The maintenance time budget ran out. Request a fresh plan to continue.".into(),
            );
        }
        d1(self.token, self.account_id, self.db, s)
            .await
            .map_err(|error| error.to_string())
    }

    fn pause(&self, ms: u64) -> impl Future<Output = ()> {
        worker::Delay::from(std::time::Duration::from_millis(ms))
    }
}

/// Runs one D1 query and answers its rows.
pub(crate) async fn d1(
    token: &str,
    account_id: &str,
    db: &str,
    s: &Statement,
) -> Result<Vec<Value>> {
    let out = call(
        token,
        Method::Post,
        &format!("/accounts/{account_id}/d1/database/{db}/query"),
        Some(&json!({ "sql": s.sql, "params": s.params })),
    )
    .await?;
    Ok(out
        .as_array()
        .and_then(|r| r.first())
        .and_then(|r| r["results"].as_array())
        .cloned()
        .unwrap_or_default())
}

/// The newest data Worker build pigeon holds, read with the platform's own account.
pub async fn artifact(parent: &Account) -> Result<Option<Artifact>> {
    let bucket = pigeon_core::r2::Bucket {
        name: data_plan::ARTIFACT_BUCKET.into(),
        jurisdiction: None,
    };
    let Ok(found) = pigeon_core::r2::get(parent, &bucket, "data-worker/current.json").await else {
        return Ok(None);
    };
    Ok(found.and_then(|b| serde_json::from_slice(&b).ok()))
}

/// What the account has of `instance`'s store and mail.
pub async fn observe(
    token: &str,
    account_id: &str,
    secrets_store: &str,
    instance: &Instance,
    built: Option<&Artifact>,
    group: Option<&super::tenancy::Group>,
) -> Result<SeenData> {
    let name = crate::data_store::store_name(instance);
    let a = account_id;
    let mut seen = SeenData {
        artifact: built.map(|b| b.digest.clone()),
        ..Default::default()
    };
    seen.bucket_exists = get(token, &format!("/accounts/{a}/r2/buckets/{name}"))
        .await?
        .is_some();
    seen.dehydrate = observe_dehydrate(token, a, instance, &name, seen.bucket_exists).await?;
    seen.database = find_database(token, a, &name).await?;
    if let Some(db) = &seen.database {
        seen.database_bytes = database_bytes(token, a, db).await;
        if let Some(bytes) = seen.database_bytes {
            seen.database_used_bytes = database_used_bytes(token, a, db, bytes).await;
        }
        (seen.tables, seen.applied) = database_inventory(token, a, db).await?;
        if seen.tables.iter().any(|t| t == "config") {
            seen.config_digest = d1(token, a, db, &datastore::config_query())
                .await?
                .first()
                .and_then(|r| r["digest"].as_str())
                .map(str::to_string);
        }
    }
    if !crate::data_store::inline(instance)
        && instance.account != crate::instances::record::AccountRef::Home
    {
        let catalog = datastore::catalog_name(&name);
        seen.catalog = find_database(token, a, &catalog).await?;
        if let Some(db) = &seen.catalog {
            seen.catalog_bytes = database_bytes(token, a, db).await;
            if let Some(bytes) = seen.catalog_bytes {
                seen.catalog_used_bytes = database_used_bytes(token, a, db, bytes).await;
            }
            (_, seen.catalog_applied) = database_inventory(token, a, db).await?;
        }
    }
    let settings = data_worker_settings(token, a, &name).await?;
    seen.worker_exists = settings.is_some();
    seen.bound_catalog = settings
        .as_ref()
        .and_then(catalog_binding)
        .map(str::to_string);
    if seen.worker_exists && data_ingest_runtime::configured(instance).is_some() {
        seen.ingest_container = data_ingest_runtime::installed(token, a, &name).await?;
    }
    // Only consult optional Queues and Secrets Store scopes on a linked account with a backup,
    // or an export, which runs on the backup queue: else its queues and consumer read as absent.
    let backup_read = instance.account == crate::instances::record::AccountRef::Home
        || crate::data_store::queued(instance);
    if backup_read {
        observe_backup(token, a, secrets_store, instance, &name, &mut seen).await?;
    }
    let sources = crate::ingest::connections::owned_bindings_for_account(instance, a)?;
    for source in sources {
        let observed = source_slot(token, a, secrets_store, &source.slot).await?;
        if let Some(provider_id) = observed {
            if let Some(group) = group.filter(|group| group.checks_incumbent_secrets(instance))
                && !group.owns_source_slot(
                    instance,
                    secrets_store,
                    &source.slot,
                    &provider_id,
                    &name,
                    settings.as_ref(),
                )
            {
                return Err(bad(format!(
                    "The existing source slot {} has no matching reviewed ownership.",
                    source.slot
                )));
            }
            seen.source_slots.push(source.slot);
        }
    }
    let Some(domain) = crate::email::domain(instance).filter(|_| crate::email::enabled(instance))
    else {
        return Ok(seen);
    };
    if let Some(zone) = data_plan::mail_zone(&domain, &instance.zones) {
        if instance.shared_sites && !zone.eq_ignore_ascii_case(&domain) {
            observe_subdomain_mail(token, a, zone, &domain, &mut seen).await?;
            if seen.subdomain_routing_enabled
                && crate::email::config(instance).is_some_and(|c| !c.destinations().is_empty())
            {
                let path = format!("/accounts/{a}/email/routing/addresses");
                let addresses = mail_list(token, &path).await.map_err(|e| {
                    bad(format!("Could not review forward destinations; check Email Routing Addresses Read or Write on the linked account: {e}"))
                })?;
                seen.destinations = addresses.iter().map(|row| {
                    parse_destination(row).ok_or_else(|| bad("Cloudflare returned a forward destination without an email address; plan again"))
                }).collect::<Result<Vec<_>>>()?;
            }
        } else if zone.eq_ignore_ascii_case(&domain) {
            if !instance.shared_sites {
                observe_mail(token, a, &domain, &mut seen).await?;
            } else if let Some(id) =
                group.and_then(|group| group.tenant_zone(&instance.id, &domain))
            {
                let zones = call(
                    token,
                    Method::Get,
                    &format!("/zones?account.id={a}&name={domain}"),
                    None,
                )
                .await?;
                if super::tenancy::evidence::exact_zone(a, &domain, &zones)? != id {
                    return Err(bad(
                        "The owned mail zone changed; review its ownership again.",
                    ));
                }
                seen.zone_id = Some(id.into());
                seen.owned_apex_mail = true;
                observe_owned_apex_mail(token, &domain, id, &mut seen).await?;
                observe_destinations(token, a, &mut seen).await?;
            }
        }
    }
    Ok(seen)
}

/// A `verified` store's report, from its Jobs audit, and its bucket's object count and newest
/// upload now (docs/plans/data-dehydrate.md); `None` unless the record says `verified`.
pub(super) async fn observe_dehydrate(
    token: &str,
    a: &str,
    instance: &Instance,
    name: &str,
    bucket_exists: bool,
) -> Result<Option<data_plan::SeenDehydrate>> {
    use pigeon_ingest::dehydrate;
    let Some(d) =
        crate::data_store::dehydrate(instance).filter(|d| d.state == dehydrate::State::Verified)
    else {
        return Ok(None);
    };
    let mut seen = data_plan::SeenDehydrate::default();
    if let (Some(audit), Some(r)) = (crate::data_store::backup_audit_bucket(instance), &d.report) {
        let audit = pigeon_core::r2::Bucket {
            name: audit.to_string(),
            jurisdiction: None,
        };
        let key = dehydrate::report_key(&instance.id, &r.generation);
        seen.report = pigeon_core::r2::get_bounded_with(
            token,
            a,
            &audit,
            &key,
            crate::data_dehydrate::AUDIT_BYTES,
        )
        .await
        .ok()
        .flatten()
        .and_then(|body| serde_json::from_slice(&body).ok());
    }
    if bucket_exists {
        let bucket = pigeon_core::r2::Bucket {
            name: name.to_string(),
            jurisdiction: None,
        };
        let (objects, newest) = pigeon_core::r2::census_with(token, a, &bucket).await?;
        seen.objects = objects;
        seen.newest_uploaded_ms =
            match newest {
                Some(text) => Some(dehydrate::iso_ms(&text).ok_or_else(|| {
                    bad("R2 answered an object time pigeon cannot read: plan again")
                })?),
                None => None,
            };
    }
    Ok(Some(seen))
}

/// Use the full name because Cloudflare's search does not match the common INGEST_SRC_ prefix.
async fn source_slot(
    token: &str,
    account: &str,
    store: &str,
    slot: &str,
) -> Result<Option<String>> {
    let listed = get(
        token,
        &format!("/accounts/{account}/secrets_store/stores/{store}/secrets?search={slot}"),
    )
    .await?
    .unwrap_or(Value::Null);
    let mut exact = listed
        .as_array()
        .into_iter()
        .flatten()
        .filter(|secret| secret["name"] == slot);
    let first = exact.next();
    if exact.next().is_some() {
        return Err(bad(format!(
            "Cloudflare reported duplicate source slot {slot}."
        )));
    }
    Ok(first.map(|secret| secret["id"].as_str().unwrap_or_default().to_string()))
}

/// Reads the account's workers.dev subdomain and the store's saved address into `seen`, which
/// the plan compares (`data_plan::reach_moved`), once the store has a Worker to reach. When
/// either read fails it keeps neither, and the plan proposes nothing for the address.
pub async fn observe_reach(
    env: &Env,
    token: &str,
    account_id: &str,
    instance: &Instance,
    seen: &mut SeenData,
) {
    if !seen.worker_exists && !crate::data_store::inline(instance) {
        return;
    }
    let key = crate::data_store::url_setting(&instance.id);
    let (Ok(subdomain), Ok(saved)) = (
        account_subdomain(token, account_id).await,
        directory(env, "setting.get", json!({ "key": key })).await,
    ) else {
        return;
    };
    seen.account_subdomain = Some(subdomain);
    seen.data_url = saved.as_str().map(str::to_string);
}

fn queue_id<'a>(queues: &'a Value, name: &str) -> Option<&'a str> {
    queues
        .as_array()?
        .iter()
        .find(|q| q["queue_name"].as_str() == Some(name))
        .and_then(|q| q["queue_id"].as_str())
}

pub(crate) async fn backup_queue_id(token: &str, account: &str, name: &str) -> Result<String> {
    let queues = call(
        token,
        Method::Get,
        &format!("/accounts/{account}/queues"),
        None,
    )
    .await?;
    queue_id(&queues, name)
        .map(str::to_string)
        .ok_or_else(|| bad(format!("queue {name} is not there")))
}

/// The backup's queues, the bucket's notification and the B2 key's presence.
async fn observe_backup(
    token: &str,
    a: &str,
    secrets_store: &str,
    instance: &Instance,
    name: &str,
    seen: &mut SeenData,
) -> Result<()> {
    let queues = call(token, Method::Get, &format!("/accounts/{a}/queues"), None).await?;
    seen.queues = queues
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q["queue_name"].as_str().map(str::to_string))
        .collect();
    let backup = datastore::backup_queue(name);
    if let Some(id) = queue_id(&queues, &backup) {
        let consumers = call(
            token,
            Method::Get,
            &format!("/accounts/{a}/queues/{id}/consumers"),
            None,
        )
        .await?;
        seen.backup_consumers = data_plan::queue_consumers(&consumers);
    }
    if seen.bucket_exists {
        let config = get(
            token,
            &format!("/accounts/{a}/event_notifications/r2/{name}/configuration"),
        )
        .await?
        .unwrap_or(Value::Null);
        seen.notification = config["queues"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|q| q["queueName"].as_str() == Some(backup.as_str()));
    }
    let slot = crate::data_store::b2_slot(instance);
    let secrets = get(
        token,
        &format!("/accounts/{a}/secrets_store/stores/{secrets_store}/secrets?search={slot}"),
    )
    .await?
    .unwrap_or(Value::Null);
    seen.backup_key = secrets
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["name"].as_str() == Some(slot.as_str()));
    Ok(())
}

/// What `data_backup_status` reads of the backup's queues, read only: each queue's id when it
/// exists, the backup queue's consumers, and whether the B2 key's slot is set (never its value).
pub(crate) struct BackupQueues {
    pub backup_id: Option<String>,
    pub dlq_id: Option<String>,
    pub consumers: Vec<data_plan::QueueConsumer>,
    pub key_set: bool,
}

/// Reads [`BackupQueues`] with the instance's own account token.
pub(crate) async fn observe_backup_queues(
    token: &str,
    a: &str,
    secrets_store: &str,
    instance: &Instance,
) -> Result<BackupQueues> {
    let name = crate::data_store::store_name(instance);
    let queues = call(token, Method::Get, &format!("/accounts/{a}/queues"), None).await?;
    let backup_id = queue_id(&queues, &datastore::backup_queue(&name)).map(str::to_string);
    let consumers = match &backup_id {
        Some(id) => data_plan::queue_consumers(
            &call(
                token,
                Method::Get,
                &format!("/accounts/{a}/queues/{id}/consumers"),
                None,
            )
            .await?,
        ),
        None => Vec::new(),
    };
    let key_set = if secrets_store.is_empty() {
        false
    } else {
        let slot = crate::data_store::b2_slot(instance);
        get(
            token,
            &format!("/accounts/{a}/secrets_store/stores/{secrets_store}/secrets?search={slot}"),
        )
        .await?
        .unwrap_or(Value::Null)
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["name"].as_str() == Some(slot.as_str()))
    };
    Ok(BackupQueues {
        backup_id,
        dlq_id: queue_id(&queues, &datastore::backup_dlq(&name)).map(str::to_string),
        consumers,
        key_set,
    })
}

/// Reads all pages of a Cloudflare list, refusing incomplete or inconsistent inventories.
async fn mail_list(token: &str, path: &str) -> Result<Vec<Value>> {
    let join = if path.contains('?') { '&' } else { '?' };
    let mut rows = Vec::new();
    let mut total = None;
    for page in 1..=100_u64 {
        let query = format!("{path}{join}page={page}&per_page=50");
        let response =
            pigeon_core::cloudflare::call_envelope(token, Method::Get, &query, &[], None).await?;
        let info = &response["result_info"];
        let invalid = || {
            bad(format!(
                "Cloudflare returned an incomplete or inconsistent list for {path}; plan again"
            ))
        };
        let batch = response["result"].as_array().ok_or_else(invalid)?;
        let count = batch.len() as u64;
        let advertised = info["total_count"].as_u64().ok_or_else(invalid)?;
        let size = info["per_page"]
            .as_u64()
            .filter(|size| *size > 0)
            .ok_or_else(invalid)?;
        if info["page"].as_u64() != Some(page)
            || info["count"].as_u64() != Some(count)
            || total.is_some_and(|old| old != advertised)
            || (page - 1).checked_mul(size) != Some(rows.len() as u64)
            || count != size.min(advertised.saturating_sub(rows.len() as u64))
        {
            return Err(invalid());
        }
        total = Some(advertised);
        rows.extend(batch.iter().cloned());
        if rows.len() as u64 == advertised {
            return Ok(rows);
        }
    }
    Err(bad(format!(
        "Cloudflare's inventory for {path} exceeds the mail review limit"
    )))
}

/// Observes a tenant's exact mail names, not the governing zone's routing or catch-all.
async fn observe_subdomain_mail(
    token: &str,
    account: &str,
    zone: &str,
    domain: &str,
    seen: &mut SeenData,
) -> Result<()> {
    if !super::record::dns_name(zone) || !super::record::dns_name(domain) {
        return Err(bad(
            "The tenant mail subdomain or its listed zone is not a valid DNS name",
        ));
    }
    let zones = call(
        token,
        Method::Get,
        &format!("/zones?account.id={account}&name={zone}"),
        None,
    )
    .await
    .map_err(|e| {
        bad(format!(
            "Could not look up {zone} for {domain}; check Zone Read on the linked account: {e}"
        ))
    })?;
    let id = super::tenancy::evidence::exact_zone(account, zone, &zones)
        .map_err(|e| bad(format!("Cannot verify the governing zone {zone} for {domain}; check the active zone and linked account: {e}")))?;
    seen.zone = Some(zone.into());
    seen.zone_id = Some(id.clone());

    let suffix = format!("._domainkey.{domain}");
    let dmarc = format!("_dmarc.{domain}");
    let mut records = Vec::new();
    for filter in [
        format!("name.exact={domain}"),
        format!("name.exact={dmarc}"),
        format!("name.endswith={suffix}"),
    ] {
        let path = format!("/zones/{id}/dns_records?{filter}");
        records.extend(mail_list(token, &path).await.map_err(|e| {
            bad(format!("Could not review DNS for {domain} in {zone}; check the linked account has DNS Read: {e}"))
        })?);
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut dns_usable = true;
    for record in &records {
        let name = record["name"]
            .as_str()
            .ok_or_else(|| {
                bad(format!(
                    "Cloudflare returned a DNS record without a name in {zone}; plan again"
                ))
            })?
            .to_ascii_lowercase();
        let name = name.trim_end_matches('.');
        if name != domain
            && name != dmarc
            && !name
                .strip_suffix(&suffix)
                .is_some_and(|label| !label.is_empty() && !label.contains('.'))
        {
            continue;
        }
        if (name == domain && matches!(record["type"].as_str(), Some("NS" | "CNAME")))
            || (name == domain
                && record["type"] == "MX"
                && !record["priority"]
                    .as_u64()
                    .is_some_and(|p| u16::try_from(p).is_ok()))
            || record["meta"]["shadowed_by"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
        {
            dns_usable = false;
        }
        if let Some(kind @ ("MX" | "TXT" | "CNAME")) = record["type"].as_str() {
            let (Some(record_id), Some(content)) =
                (mail_id(&record["id"]), record["content"].as_str())
            else {
                return Err(bad(format!(
                    "Cloudflare returned an incomplete mail DNS record for {name}; review DNS and plan again"
                )));
            };
            if !ids.insert(record_id) {
                return Err(bad(format!(
                    "Cloudflare repeated a DNS record for {name}; plan again"
                )));
            }
            seen.dns.push(DnsRecord {
                id: record_id.into(),
                name: name.into(),
                kind: kind.into(),
                content: content.into(),
            });
        } else if !record["type"].is_string() {
            return Err(bad(format!(
                "Cloudflare returned a DNS record without a type for {name}; plan again"
            )));
        }
    }
    // Cloudflare publishes no DKIM key for a routed subdomain; it signs with the zone apex's
    // `cfYYYY-N._domainkey.<zone>` key. Read those apex selectors as evidence only: they are
    // not the tenant's records, so they stay out of `seen.dns` and its review.
    let zone_lower = zone.trim_end_matches('.').to_ascii_lowercase();
    let apex_suffix = format!("._domainkey.{zone_lower}");
    let path = format!("/zones/{id}/dns_records?type=TXT&name.endswith={apex_suffix}");
    let mut apex_dkim = Vec::new();
    for record in mail_list(token, &path).await.map_err(|e| {
        bad(format!(
            "Could not review DKIM for {zone}; check the linked account has DNS Read: {e}"
        ))
    })? {
        let Some(name) = record["name"].as_str() else {
            continue;
        };
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if record["type"] != "TXT"
            || !name
                .strip_suffix(&apex_suffix)
                .is_some_and(|label| !label.is_empty() && !label.contains('.'))
        {
            continue;
        }
        let (Some(record_id), Some(content)) = (mail_id(&record["id"]), record["content"].as_str())
        else {
            continue;
        };
        apex_dkim.push(DnsRecord {
            id: record_id.into(),
            name,
            kind: "TXT".into(),
            content: content.into(),
        });
    }
    let evidence: Vec<_> = seen.dns.iter().chain(&apex_dkim).cloned().collect();
    seen.subdomain_routing_enabled =
        dns_usable && subdomain_mail_dns(domain, &zone_lower, &evidence);
    if seen.subdomain_routing_enabled {
        seen.email_rules = Some(literal_rules(token, &id).await.map_err(|e| {
            bad(format!("Could not review all Email Routing rules in {zone}; check Email Routing Rules Read or Write on the linked zone: {e}"))
        })?.0);
    }
    Ok(())
}

/// Join the quoted chunks in Cloudflare's DNS TXT representation (long DKIM keys
/// are split at 255 bytes). Escaped or malformed values are not readiness evidence.
fn mail_txt(raw: &str) -> Option<String> {
    let mut raw = raw.trim();
    if !raw.starts_with('"') {
        return (!raw.contains(['"', '\\'])).then(|| raw.to_owned());
    }
    let mut value = String::new();
    while !raw.is_empty() {
        let (chunk, rest) = raw.strip_prefix('"')?.split_once('"')?;
        if chunk.contains('\\') || chunk.len() > 255 {
            return None;
        }
        value.push_str(chunk);
        raw = rest.trim_start();
    }
    Some(value)
}

/// Require Cloudflare's three MX hosts and its SPF include on this exact subdomain, and
/// Cloudflare's routing DKIM (`cfYYYY-N._domainkey`, `v=DKIM1`) on the subdomain or, since
/// Cloudflare creates none for a routed subdomain, on the apex of its governing `zone`.
/// This is DNS evidence, not an apex status check or a mail delivery probe.
pub fn subdomain_mail_dns(domain: &str, zone: &str, dns: &[DnsRecord]) -> bool {
    let mut mx: Vec<_> = dns
        .iter()
        .filter(|r| r.name == domain && r.kind == "MX")
        .map(|r| r.content.trim_end_matches('.').to_ascii_lowercase())
        .collect();
    mx.sort_unstable();
    if mx
        != [
            "route1.mx.cloudflare.net",
            "route2.mx.cloudflare.net",
            "route3.mx.cloudflare.net",
        ]
    {
        return false;
    }
    if !owned_apex_spf_usable(domain, dns, true) {
        return false;
    }
    cloudflare_dkim(&format!("._domainkey.{domain}"), dns)
        || (domain
            .strip_suffix(zone)
            .is_some_and(|label| label.len() > 1 && label.ends_with('.'))
            && cloudflare_dkim(&format!("._domainkey.{zone}"), dns))
}

/// A live route requires Cloudflare's include. Before enabling routing, no SPF is also safe.
pub(crate) fn owned_apex_spf_usable(domain: &str, dns: &[DnsRecord], required: bool) -> bool {
    let texts: Vec<_> = dns
        .iter()
        .filter(|r| r.name == domain && r.kind == "TXT")
        .map(|r| mail_txt(&r.content))
        .collect();
    // Cloudflare supports merging positive include mechanisms into one SPF record.
    let mut spf = texts.iter().flatten().filter_map(|txt| {
        let mut terms = txt.split_ascii_whitespace();
        terms
            .next()
            .is_some_and(|v| v.eq_ignore_ascii_case("v=spf1"))
            .then_some(terms)
    });
    let Some(policy) = spf.next() else {
        return !required
            && dns
                .iter()
                .filter(|r| r.name == domain && r.kind == "TXT")
                .all(|r| {
                    !r.content
                        .trim_start()
                        .trim_start_matches('"')
                        .to_ascii_lowercase()
                        .starts_with("v=spf1")
                });
    };
    let mut terms: Vec<_> = policy.collect();
    spf.next().is_none()
        && matches!(terms.pop(), Some("~all" | "-all"))
        && terms
            .iter()
            .filter(|s| s.eq_ignore_ascii_case("include:_spf.mx.cloudflare.net"))
            .count()
            == 1
        && terms.iter().all(|s| {
            s.to_ascii_lowercase()
                .strip_prefix("include:")
                .is_some_and(|name| {
                    name == "_spf.mx.cloudflare.net"
                        || name.split('.').all(|label| {
                            !label.is_empty()
                                && label
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        })
                })
        })
}

/// One Cloudflare routing DKIM key, `cfYYYY-N<suffix>` with `v=DKIM1` and a base64 key, alone
/// at its name.
fn cloudflare_dkim(suffix: &str, dns: &[DnsRecord]) -> bool {
    dns.iter().any(|r| {
        let Some(txt) = mail_txt(&r.content) else {
            return false;
        };
        r.kind == "TXT"
            && dns
                .iter()
                .filter(|other| other.name == r.name && other.kind == "TXT")
                .count()
                == 1
            && r.name
                .strip_suffix(suffix)
                .and_then(|s| s.strip_prefix("cf"))
                .and_then(|s| s.split_once('-'))
                .is_some_and(|(year, selector)| {
                    year.len() == 4
                        && year.bytes().all(|b| b.is_ascii_digit())
                        && !selector.is_empty()
                        && selector.bytes().all(|b| b.is_ascii_digit())
                })
            && txt.split(';').next() == Some("v=DKIM1")
            && txt.split(';').any(|part| {
                part.trim().strip_prefix("p=").is_some_and(|key| {
                    !key.is_empty()
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
                })
            })
    })
}

fn mail_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Keep every literal matcher, including those in disabled rules or rules with other actions.
fn parse_literal_rule(rule: &Value) -> Option<Vec<SeenEmailRule>> {
    let id = mail_id(&rule["id"])?;
    let enabled = rule["enabled"].as_bool()?;
    let matchers = rule["matchers"].as_array()?;
    if matchers.is_empty() {
        return None;
    }
    let worker = match rule["actions"].as_array().map(Vec::as_slice) {
        Some([action]) if action["type"] == "worker" && matchers.len() == 1 => {
            match action["value"].as_array().map(Vec::as_slice) {
                Some([target]) => target.as_str().filter(|s| !s.is_empty()).map(str::to_owned),
                _ => None,
            }
        }
        _ => None,
    };
    let mut literal = Vec::new();
    for matcher in matchers {
        match matcher["type"].as_str()? {
            "literal" if matcher["field"] == "to" => {
                let address = matcher["value"].as_str()?;
                let (local, domain) = address.split_once('@')?;
                if local.is_empty()
                    || domain.is_empty()
                    || domain.contains('@')
                    || address.chars().any(char::is_whitespace)
                {
                    return None;
                }
                literal.push(SeenEmailRule {
                    id: id.into(),
                    address: address.into(),
                    enabled,
                    worker: worker.clone(),
                });
            }
            "all" => (),
            _ => return None,
        }
    }
    Some(literal)
}

async fn literal_rules(
    token: &str,
    zone_id: &str,
) -> Result<(Vec<SeenEmailRule>, std::collections::BTreeSet<String>)> {
    let mut rules = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    // The explicit zone endpoint accepts Email Routing Rules Read or Write. The
    // separate account-wide list requires Email Routing Account Rules Read.
    for row in mail_list(token, &format!("/zones/{zone_id}/email/routing/rules")).await? {
        let id = mail_id(&row["id"]).ok_or_else(|| bad("Cloudflare returned an Email Routing rule without a valid ID; review the dashboard"))?;
        let parsed = parse_literal_rule(&row).ok_or_else(|| bad("Cloudflare returned an unrecognized Email Routing rule; review the rules in the dashboard"))?;
        if !ids.insert(id.to_ascii_lowercase()) {
            return Err(bad("Cloudflare repeated an Email Routing rule; plan again"));
        }
        rules.extend(parsed);
    }
    Ok((rules, ids))
}

const CATCH_ALL_NAME: &str = "pigeon: every address to the data Worker";

/// Only authoritative apex DNS and routing evidence is relevant to an owned zone's catch-all.
async fn observe_owned_apex_mail(
    token: &str,
    zone: &str,
    zone_id: &str,
    seen: &mut SeenData,
) -> Result<()> {
    let suffix = format!("._domainkey.{zone}");
    let mut ids = std::collections::BTreeSet::new();
    for filter in [
        format!("name.exact={zone}"),
        format!("type=TXT&name.endswith={suffix}"),
    ] {
        let path = format!("/zones/{zone_id}/dns_records?{filter}");
        for row in mail_list(token, &path).await? {
            let invalid =
                || bad("Cloudflare returned incomplete or inconsistent apex mail DNS evidence.");
            let id = mail_id(&row["id"]).ok_or_else(invalid)?;
            let name = row["name"]
                .as_str()
                .ok_or_else(invalid)?
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let kind = row["type"].as_str().ok_or_else(invalid)?;
            let content = row["content"].as_str().ok_or_else(invalid)?;
            let apex_mail = name == zone && matches!(kind, "MX" | "TXT");
            let apex_dkim = kind == "TXT"
                && name
                    .strip_suffix(&suffix)
                    .is_some_and(|label| !label.is_empty() && !label.contains('.'));
            if apex_mail || apex_dkim {
                if !ids.insert(id.to_ascii_lowercase())
                    || row["meta"]["shadowed_by"]
                        .as_array()
                        .is_some_and(|ids| !ids.is_empty())
                {
                    return Err(invalid());
                }
                seen.dns.push(DnsRecord {
                    id: id.into(),
                    name,
                    kind: kind.into(),
                    content: content.into(),
                });
            }
        }
    }
    let routing = get(token, &format!("/zones/{zone_id}/email/routing")).await?;
    if let Some(routing) = routing {
        seen.routing_enabled = routing["enabled"].as_bool().ok_or_else(|| {
            bad("Cloudflare did not report whether apex Email Routing is enabled.")
        })?;
    }
    if !seen.routing_enabled {
        let wanted = get(token, &format!("/zones/{zone_id}/email/routing/dns"))
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        seen.routing_dns = routing_records(&wanted);
    }

    if let Some(rule) = get(
        token,
        &format!("/zones/{zone_id}/email/routing/rules/catch_all"),
    )
    .await?
    {
        match rule["enabled"].as_bool() {
            Some(false) => (),
            Some(true) => {
                if rule["name"] == CATCH_ALL_NAME
                    && let Some([matcher]) = rule["matchers"].as_array().map(Vec::as_slice)
                    && matcher["type"] == "all"
                    && let Some([action]) = rule["actions"].as_array().map(Vec::as_slice)
                    && action["type"] == "worker"
                    && let Some([worker]) = action["value"].as_array().map(Vec::as_slice)
                    && let Some(worker) = worker.as_str().filter(|name| !name.is_empty())
                {
                    seen.catch_all = Some(worker.into());
                } else {
                    seen.catch_all_other = true;
                }
            }
            None => {
                return Err(bad(
                    "Cloudflare returned an unrecognized apex catch-all rule.",
                ));
            }
        }
    }
    seen.email_rules = Some(literal_rules(token, zone_id).await?.0);
    Ok(())
}

async fn recheck_owned_apex_mail(
    a: &Apply<'_>,
    instance: &Instance,
    zone: &str,
    zone_id: &str,
    adds: Option<&[String]>,
) -> Result<()> {
    if crate::email::tenant_apex(instance).as_deref() != Some(zone)
        || !super::tenancy::group(a.env, a.account_id)
            .await?
            .is_some_and(|group| {
                a.shared_token.is_some_and(|token| {
                    group.owns_active_tenant_zone(&instance.id, token, zone, zone_id)
                })
            })
    {
        return Err(bad(
            "The tenant's approval no longer covers this mail zone; plan again.",
        ));
    }
    let mut seen = SeenData::default();
    observe_owned_apex_mail(a.token, zone, zone_id, &mut seen).await?;
    if let Some(reason) = data_plan::owned_apex_conflict(zone, &seen) {
        return Err(bad(reason));
    }
    if seen.catch_all.is_some() || seen.catch_all_other {
        return Err(bad(
            "The apex catch-all already has an enabled action; review it and plan again.",
        ));
    }
    if let Some(adds) = adds {
        if seen.routing_enabled || data_plan::routing_adds(&seen.routing_dns, &seen.dns) != adds {
            return Err(bad(
                "Apex Email Routing or its planned DNS writes changed; plan again.",
            ));
        }
    } else if !seen.routing_enabled {
        return Err(bad("Apex Email Routing is not enabled; plan again."));
    }
    Ok(())
}

/// The email domain's zone, its mail records, Email Routing, the catch-all and the account's
/// forward destinations.
async fn observe_mail(token: &str, a: &str, domain: &str, seen: &mut SeenData) -> Result<()> {
    seen.zone_id = zone_id(token, a, domain).await?;
    let Some(z) = seen.zone_id.clone() else {
        return Ok(());
    };
    let records = call(
        token,
        Method::Get,
        &format!("/zones/{z}/dns_records?per_page=500"),
        None,
    )
    .await?;
    seen.dns = records
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| matches!(r["type"].as_str(), Some("MX" | "TXT" | "CNAME")))
        .map(|r| DnsRecord {
            id: r["id"].as_str().unwrap_or_default().into(),
            name: r["name"].as_str().unwrap_or_default().into(),
            kind: r["type"].as_str().unwrap_or_default().into(),
            content: r["content"].as_str().unwrap_or_default().into(),
        })
        .collect();
    let routing = get(token, &format!("/zones/{z}/email/routing"))
        .await?
        .unwrap_or(Value::Null);
    seen.routing_enabled = routing["enabled"].as_bool().unwrap_or(false);
    if !seen.routing_enabled {
        // What turning it on writes, for the plan to show; unread, the plan says it generally.
        let wanted = get(token, &format!("/zones/{z}/email/routing/dns"))
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        seen.routing_dns = routing_records(&wanted);
    }
    let catch_all = get(token, &format!("/zones/{z}/email/routing/rules/catch_all"))
        .await?
        .unwrap_or(Value::Null);
    if catch_all["enabled"].as_bool() == Some(true) {
        let action = &catch_all["actions"][0];
        if action["type"].as_str() == Some("worker") {
            seen.catch_all = action["value"][0].as_str().map(str::to_string);
        } else {
            seen.catch_all_other = true;
        }
    }
    observe_destinations(token, a, seen).await
}

async fn observe_destinations(token: &str, a: &str, seen: &mut SeenData) -> Result<()> {
    let addresses = call(
        token,
        Method::Get,
        &format!("/accounts/{a}/email/routing/addresses?per_page=50"),
        None,
    )
    .await?;
    seen.destinations = addresses
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_destination)
        .collect();
    Ok(())
}

fn parse_destination(row: &Value) -> Option<SeenDestination> {
    Some(SeenDestination {
        email: row["email"].as_str()?.to_ascii_lowercase(),
        verified: !row["verified"].is_null(),
    })
}

/// The records of Cloudflare's Email Routing DNS answer: a list, or one under `record` or
/// `records`; an MX's priority is kept in its content.
fn routing_records(v: &Value) -> Vec<DnsRecord> {
    let list = v
        .as_array()
        .or_else(|| v["record"].as_array())
        .or_else(|| v["records"].as_array());
    list.into_iter()
        .flatten()
        .filter_map(|r| {
            let kind = r["type"].as_str()?.to_string();
            let mut content = r["content"].as_str()?.to_string();
            if let Some(p) = r["priority"].as_u64() {
                content = format!("{content} (priority {p})");
            }
            Some(DnsRecord {
                id: String::new(),
                name: r["name"].as_str().unwrap_or_default().to_string(),
                kind,
                content,
            })
        })
        .collect()
}

/// What an apply needs beyond the steps.
pub struct Apply<'a> {
    pub env: &'a Env,
    /// The platform's own account, which holds the builds.
    pub parent: &'a Account,
    pub token: &'a str,
    pub account_id: &'a str,
    pub secrets_store: &'a str,
    pub built: Option<&'a Artifact>,
    /// The active shared account apply's token, when the instance is a shared account tenant:
    /// what it mints is recorded as its own in the account inventory.
    pub shared_token: Option<&'a str>,
    /// The Directory approval, used to deduplicate a cleanup start.
    pub operation_id: Option<&'a str>,
}

/// Applies each changing step of `steps` in order, recording each in `ledger` as it is done.
/// Answers a line per step done.
pub async fn run(
    a: &Apply<'_>,
    instance: &Instance,
    steps: &[Step],
    ledger: &mut Ledger,
) -> Result<Vec<String>> {
    let (t, acc) = (a.token, a.account_id);
    let name = crate::data_store::store_name(instance);
    let catalog = datastore::catalog_name(&name);
    let home = instance.account == crate::instances::record::AccountRef::Home;
    let inline = crate::data_store::inline(instance);
    let standalone = !inline && !home;
    let mut database = None;
    let mut catalog_database = None;
    let mut done = Vec::new();
    for step in steps.iter().filter(|s| s.changes()) {
        let line = match step {
            Step::CreateBucket { name, .. } => {
                call(
                    t,
                    Method::Post,
                    &format!("/accounts/{acc}/r2/buckets"),
                    Some(&json!({ "name": name })),
                )
                .await?;
                format!("created bucket {name}")
            }
            Step::CreateDatabase {
                name: database_name,
            } => {
                let found = if database_name == &name {
                    &mut database
                } else if standalone && database_name == &catalog {
                    &mut catalog_database
                } else {
                    return Err(bad("the approved database is outside this Data store"));
                };
                let made = call(
                    t,
                    Method::Post,
                    &format!("/accounts/{acc}/d1/database"),
                    Some(&json!({ "name": database_name })),
                )
                .await?;
                *found = made["uuid"].as_str().map(str::to_string);
                format!("created D1 database {database_name}")
            }
            Step::Migrate {
                database: database_name,
                migrations,
            } => {
                let (found, available): (_, Vec<_>) = if database_name == &name {
                    (
                        &mut database,
                        if home && !inline {
                            datastore::MIGRATIONS.iter().collect()
                        } else {
                            datastore::main_migrations(standalone).collect()
                        },
                    )
                } else if standalone && database_name == &catalog {
                    (
                        &mut catalog_database,
                        datastore::CATALOG_MIGRATIONS.iter().collect(),
                    )
                } else {
                    return Err(bad("the approved migration is outside this Data store"));
                };
                if migrations
                    .iter()
                    .any(|id| !available.iter().any(|m| m.id == id))
                {
                    return Err(bad("the approved migration is for another database"));
                }
                let db = database_id(t, acc, database_name, found).await?;
                let target = AccountD1 {
                    token: t,
                    account_id: acc,
                    db: &db,
                    deadline_ms: Some(worker::js_sys::Date::now() + MAINTENANCE_BUDGET_MS),
                };
                let work = migrate(&target, &available, migrations);
                let main_db = if database_name == &name {
                    db.clone()
                } else {
                    database_id(t, acc, &name, &mut database).await?
                };
                let main = AccountD1 {
                    token: t,
                    account_id: acc,
                    db: &main_db,
                    deadline_ms: None,
                };
                if datastore::d1_exists(
                    &datastore::d1_paced(&main, &datastore::archive_deletion_table_query(), 0)
                        .await
                        .map_err(bad)?,
                    "present",
                )
                .map_err(bad)?
                {
                    datastore::with_archive_maintenance(&main, work)
                        .await
                        .map_err(bad)?;
                } else {
                    work.await.map_err(bad)?;
                }
                format!("applied migrations {}", migrations.join(", "))
            }
            Step::DropLegacyCatalog {
                database: database_name,
                database_id: db,
                catalog_id,
                tables,
            } => {
                let settings = data_worker_settings(t, acc, &name).await?;
                if !standalone
                    || database_name != &name
                    || tables
                        .iter()
                        .any(|table| !datastore::LEGACY_CATALOG_TABLES.contains(&table.as_str()))
                    || !ledger.databases.contains(&name)
                    || !ledger.databases.contains(&catalog)
                    || find_database(t, acc, &name).await?.as_ref() != Some(db)
                    || find_database(t, acc, &catalog).await?.as_ref() != Some(catalog_id)
                    || settings.as_ref().and_then(|s| d1_binding(s, "DB")) != Some(db.as_str())
                    || settings.as_ref().and_then(catalog_binding) != Some(catalog_id.as_str())
                {
                    return Err(bad(
                        "the approved catalog cleanup is outside the current cutover",
                    ));
                }
                verify_catalog_runtime(a.env, instance).await?;
                if tables.is_empty() {
                    let main = AccountD1 {
                        token: t,
                        account_id: acc,
                        db,
                        deadline_ms: None,
                    };
                    datastore::with_archive_maintenance(&main, async { Ok(()) })
                        .await
                        .map_err(bad)?;
                    "released the archive maintenance trigger".into()
                } else {
                    let operation_id = a
                        .operation_id
                        .ok_or_else(|| bad("Catalog cleanup requires an owner approval."))?;
                    crate::data_store::start_catalog_cleanup(a.env, instance, operation_id, tables)
                        .await?;
                    format!(
                        "Data Worker accepted cleanup of {} derived tables; follow data_database_stats",
                        tables.len()
                    )
                }
            }
            Step::UploadDataWorker {
                name,
                artifact,
                database: database_name,
                catalog: catalog_name,
                backup,
                mail_import,
                mail_import_audit,
                ingest_runtime,
                publisher,
                scaleway_compute,
                digitalocean_compute,
                backup_rescan,
                dehydrate,
                export,
                replaces,
                ..
            } => {
                if export.as_deref() != crate::data_store::export_binding(instance).as_ref() {
                    return Err(bad("the approved Data export changed: plan again"));
                }
                // The deletion's own upload binds `dehydrated` while the record still says
                // `verified`: the plan includes it only then.
                let deletion = *dehydrate == Some(pigeon_ingest::dehydrate::Binding::Dehydrated)
                    && crate::data_store::dehydrate(instance)
                        .is_some_and(|d| d.state == pigeon_ingest::dehydrate::State::Verified);
                if *dehydrate != crate::data_store::dehydrate_binding(instance) && !deletion {
                    return Err(bad(
                        "the store's approved dehydrate state changed: plan again",
                    ));
                }
                // The generation it binds is the ledger's rescan, or the next one a rescan plan
                // asked for, never another.
                if backup_rescan.is_some_and(|n| {
                    n != ledger.backup_rescans && Some(n) != ledger.backup_rescans.checked_add(1)
                }) {
                    return Err(bad(
                        "the approved backup rescan no longer follows the ledger: plan again",
                    ));
                }
                if *mail_import != crate::data_store::mail_import_enabled(instance)
                    || mail_import_audit.as_deref()
                        != crate::data_store::mail_import_audit_bucket(instance)
                {
                    return Err(bad(
                        "the approved historical mail import setting changed: plan again",
                    ));
                }
                let built = a
                    .built
                    .filter(|b| &b.digest == artifact)
                    .ok_or_else(|| bad("the approved build is no longer the newest: plan again"))?;
                if name != database_name
                    || catalog_name.as_deref() != standalone.then_some(catalog.as_str())
                {
                    return Err(bad(
                        "the approved Data Worker database bindings changed: plan again",
                    ));
                }
                let db = database_id(t, acc, database_name, &mut database).await?;
                let catalog_id = if standalone {
                    Some(database_id(t, acc, &catalog, &mut catalog_database).await?)
                } else {
                    None
                };
                if catalog_id.as_ref() == Some(&db) {
                    return Err(bad(
                        "the Data Worker needs separate main and catalog databases",
                    ));
                }
                if ingest_runtime.as_ref() != data_ingest_runtime::configured(instance) {
                    return Err(bad(
                        "the approved Backblaze container changed, so the Data Worker needs a new plan",
                    ));
                }
                if !instance.shared_sites
                    && let Some(reservation) = a.shared_token
                {
                    if data_worker_settings(t, acc, name).await?.is_some() != *replaces {
                        return Err(bad(
                            "The incumbent Data Worker's presence changed. Review a new plan.",
                        ));
                    }
                    if ingest_runtime.is_some() {
                        let group = super::tenancy::group(a.env, acc)
                            .await?
                            .ok_or_else(|| bad("The shared account inventory disappeared."))?;
                        group
                            .verify_incumbent_runtime_apply(instance, ledger, t, reservation, name)
                            .await?;
                    }
                }
                let current_compute =
                    crate::ingest::scaleway_compute::registry(a.env, &instance.id).await?;
                if scaleway_compute != &current_compute
                    || scaleway_compute
                        .as_ref()
                        .is_some_and(|registry| registry.account != a.account_id)
                {
                    return Err(bad(
                        "the approved Scaleway credentials changed; review a new Data Worker plan",
                    ));
                }
                let current_compute =
                    crate::ingest::digitalocean_compute::registry(a.env, &instance.id).await?;
                if digitalocean_compute.as_deref() != current_compute.as_ref()
                    || digitalocean_compute
                        .as_ref()
                        .is_some_and(|registry| registry.account != a.account_id)
                {
                    return Err(bad(
                        "the approved DigitalOcean credentials changed; review a new Data Worker plan",
                    ));
                }
                upload(
                    a,
                    instance,
                    name,
                    built,
                    &db,
                    UploadOptions {
                        catalog_id: catalog_id.as_deref(),
                        backup: backup.is_some(),
                        backup_rescan: backup_rescan.unwrap_or(0),
                        dehydrate: *dehydrate,
                        export: export.as_deref(),
                        ingest_runtime: ingest_runtime.as_ref(),
                        publisher: publisher.as_ref(),
                        expected: super::data_mint::expected(instance, ledger).map(str::to_string),
                        scaleway_compute: scaleway_compute.as_ref(),
                        digitalocean_compute: digitalocean_compute.as_deref(),
                    },
                )
                .await?;
                // Keep Worker ownership even if Cloudflare's container application is not yet
                // visible. Observe will request the same pinned attachment on the next plan.
                plan::record(ledger, step);
                if ingest_runtime.is_some() {
                    data_ingest_runtime::attach(t, acc, name).await?;
                }
                format!("uploaded data Worker {name} (build {artifact})")
            }
            Step::WriteEmailConfig { digest, .. } => {
                let config = crate::email::config(instance)
                    .filter(|c| &c.digest() == digest)
                    .ok_or_else(|| {
                        bad("the email configuration changed since the plan: plan again")
                    })?;
                let db = database_id(t, acc, &name, &mut database).await?;
                d1(t, acc, &db, &datastore::config_statement(&config, &now())).await?;
                "wrote the email configuration".to_string()
            }
            Step::CreateQueue {
                name: q,
                consumer,
                dead_letter,
            } => {
                let made = call(
                    t,
                    Method::Post,
                    &format!("/accounts/{acc}/queues"),
                    Some(&json!({ "queue_name": q })),
                )
                .await?;
                let id = made["queue_id"].as_str().unwrap_or_default().to_string();
                if let Some(script) = consumer {
                    call(
                        t,
                        Method::Post,
                        &format!("/accounts/{acc}/queues/{id}/consumers"),
                        Some(&json!({
                            "type": "worker", "script_name": script,
                            "dead_letter_queue": dead_letter,
                            "settings": { "batch_size": 10, "max_retries": datastore::BACKUP_MAX_RETRIES },
                        })),
                    )
                    .await?;
                }
                format!("created queue {q}")
            }
            Step::ConfigureBackupConsumer {
                queue,
                worker,
                dead_letter,
            } => {
                let id = backup_queue_id(t, acc, queue).await?;
                call(
                    t, Method::Post,
                    &format!("/accounts/{acc}/queues/{id}/consumers"),
                    Some(&json!({
                        "type": "worker", "script_name": worker,
                        "dead_letter_queue": dead_letter,
                        "settings": { "batch_size": 1, "max_retries": datastore::BACKUP_MAX_RETRIES }
                    })),
                ).await?;
                format!("configured backup consumer on {queue}")
            }
            Step::StartBrowseBackfill => {
                if a.shared_token.is_some() {
                    verify_catalog_runtime(a.env, instance).await?;
                }
                let (url, key) = crate::data_store::reach(a.env, instance).await?;
                crate::ingest::net::data_post(
                    &url,
                    pigeon_ingest::browse_run::BACKFILL_PATH,
                    &key,
                    worker::Date::now().as_millis() as i64,
                    &json!({"action":"start", "instance":instance.id}),
                )
                .await?;
                "started or resumed the bounded Data catalog replay".to_string()
            }
            Step::QueueBackupInventory {
                queue,
                generation,
                rescan,
            } => {
                let id = backup_queue_id(t, acc, queue).await?;
                let body = pigeon_ingest::backup_inventory::Message::Inventory {
                    generation: generation.clone(),
                    cursor: None,
                };
                call(
                    t,
                    Method::Post,
                    &format!("/accounts/{acc}/queues/{id}/messages"),
                    Some(&json!({ "body": body, "content_type": "json" })),
                )
                .await?;
                match rescan {
                    Some(n) => format!("queued Data backup rescan {n}'s inventory on {queue}"),
                    None => format!("queued the initial Data backup inventory on {queue}"),
                }
            }
            Step::AddBucketNotification { bucket, queue } => {
                let id = backup_queue_id(t, acc, queue).await?;
                call(
                    t,
                    Method::Put,
                    &format!("/accounts/{acc}/event_notifications/r2/{bucket}/configuration/queues/{id}"),
                    Some(&json!({ "rules": [{ "actions": ["PutObject", "CopyObject", "CompleteMultipartUpload"] }] })),
                )
                .await?;
                format!("bucket {bucket} now sends new objects to {queue}")
            }
            Step::SetMultipartLifecycle { bucket } => {
                let path = format!("/accounts/{acc}/r2/buckets/{bucket}/lifecycle");
                let current = call(t, Method::Get, &path, None).await?;
                let next = super::data_publisher::lifecycle_with_ours(&current["rules"]);
                call(t, Method::Put, &path, Some(&next)).await?;
                format!("bucket {bucket} now aborts incomplete multipart uploads after 7 days")
            }
            Step::RemovePublisherSlot { store, id, slot } => {
                call(
                    t,
                    Method::Delete,
                    &format!("/accounts/{acc}/secrets_store/stores/{store}/secrets/{id}"),
                    None,
                )
                .await?;
                format!("removed the earlier multipart publisher credential {slot}")
            }
            Step::MintPublisherToken { bucket, store } => {
                // Only the instance's own Data bucket, and only while its record asks for it.
                if !super::data_mint::mints(instance) || *bucket != name {
                    return Err(bad("the approved minted publisher changed: plan again"));
                }
                let minted = super::data_mint::mint(
                    t,
                    acc,
                    instance,
                    bucket,
                    store,
                    worker::js_sys::Date::now() as i64,
                )
                .await?;
                if let Some(shared) = a.shared_token {
                    // The token is this tenant's alone; unrecorded, it is revoked at once.
                    let recorded = crate::users::directory(
                        a.env,
                        "cf.tenancy.token",
                        serde_json::json!({
                            "account": acc, "instance": instance.id, "token": shared,
                            "id": minted.token,
                        }),
                    )
                    .await
                    .and_then(super::tenancy::success);
                    if let Err(error) = recorded {
                        let _ = super::data_mint::revoke(t, acc, &minted.token).await;
                        return Err(error);
                    }
                }
                let line = format!(
                    "minted bucket-scoped R2 token {} ({}) for {bucket}; plan again to bind it",
                    minted.name, minted.token
                );
                super::data_mint::record_mint(ledger, minted);
                line
            }
            Step::RevokePublisherToken { token, bucket } => {
                if !ledger.multipart_retired.contains(token) {
                    return Err(bad("that token is not one pigeon retired: plan again"));
                }
                super::data_mint::revoke(t, acc, token).await?;
                super::data_mint::record_revoke(
                    ledger,
                    token,
                    bucket,
                    worker::js_sys::Date::now() as i64,
                );
                format!("revoked the earlier minted R2 token {token}")
            }
            Step::RemoveStaleDns {
                zone_id,
                id,
                name,
                kind,
                content,
                ..
            } => {
                if instance.shared_sites {
                    return Err(bad(
                        "Tenant mail does not delete DNS records; review them in the dashboard",
                    ));
                }
                // Exactly the record shown: re-read it and delete only if it is unchanged.
                let now = get(t, &format!("/zones/{zone_id}/dns_records/{id}")).await?;
                let same = now.as_ref().is_some_and(|r| {
                    r["name"].as_str() == Some(name.as_str())
                        && r["type"].as_str() == Some(kind.as_str())
                        && r["content"].as_str() == Some(content.as_str())
                });
                if !same {
                    return Err(bad(format!(
                        "{kind} {name} changed since the plan; nothing more was done"
                    )));
                }
                call(
                    t,
                    Method::Delete,
                    &format!("/zones/{zone_id}/dns_records/{id}"),
                    None,
                )
                .await?;
                format!("deleted stale {kind} {name}")
            }
            Step::EnableEmailRouting {
                zone,
                zone_id,
                adds,
            } => {
                if instance.shared_sites {
                    recheck_owned_apex_mail(a, instance, zone, zone_id, Some(adds)).await?;
                }
                call(
                    t,
                    Method::Post,
                    &format!("/zones/{zone_id}/email/routing/enable"),
                    Some(&json!({})),
                )
                .await?;
                format!("Email Routing on for {zone}")
            }
            Step::SetCatchAll {
                zone,
                zone_id,
                worker,
            } => {
                if instance.shared_sites {
                    if crate::data_store::worker(instance).as_deref() != Some(worker) {
                        return Err(bad("The tenant catch-all must use its own Data Worker."));
                    }
                    recheck_owned_apex_mail(a, instance, zone, zone_id, None).await?;
                }
                call(
                    t,
                    Method::Put,
                    &format!("/zones/{zone_id}/email/routing/rules/catch_all"),
                    Some(&json!({
                        "name": CATCH_ALL_NAME,
                        "enabled": true,
                        "matchers": [{ "type": "all" }],
                        "actions": [{ "type": "worker", "value": [worker] }],
                    })),
                )
                .await?;
                if instance.shared_sites && !ledger.tenant_catch_alls.contains(zone_id) {
                    ledger.tenant_catch_alls.push(zone_id.clone());
                }
                format!("catch-all of {zone} sends to {worker}")
            }
            Step::CreateEmailRule {
                zone,
                zone_id,
                domain,
                address,
                worker,
            } => {
                let config = crate::email::config(instance)
                    .filter(|config| &config.domain == domain)
                    .ok_or_else(|| bad("The tenant mail configuration changed; plan again"))?;
                if !instance.shared_sites
                    || zone.eq_ignore_ascii_case(domain)
                    || data_plan::mail_zone(domain, &instance.zones) != Some(zone.as_str())
                    || crate::data_store::worker(instance).as_deref() != Some(worker.as_str())
                    || !config
                        .addresses
                        .iter()
                        .any(|a| format!("{}@{domain}", a.local) == *address)
                    || mail_id(&json!(zone_id)).is_none()
                {
                    return Err(bad(
                        "The literal rule is outside the approved tenant mail configuration; plan again",
                    ));
                }
                let (rules, existing_ids) = literal_rules(t, zone_id).await.map_err(|e| {
                    bad(format!("Could not recheck the complete Email Routing rule list in {zone}; no rule was created: {e}"))
                })?;
                if rules
                    .iter()
                    .any(|r| r.address.eq_ignore_ascii_case(address))
                {
                    return Err(bad(format!(
                        "A literal rule for {address} already exists in {zone}; review it in the dashboard and plan again"
                    )));
                }
                let result = call(
                    t,
                    Method::Post,
                    &format!("/zones/{zone_id}/email/routing/rules"),
                    Some(&json!({
                        "name": format!("pigeon: {address}"),
                        "enabled": true,
                        "matchers": [{ "type": "literal", "field": "to", "value": address }],
                        "actions": [{ "type": "worker", "value": [worker] }],
                    })),
                )
                .await?;
                let id = parse_literal_rule(&result)
                    .and_then(|rules| match rules.as_slice() {
                        [rule] if rule.enabled && rule.address.eq_ignore_ascii_case(address)
                            && rule.worker.as_deref() == Some(worker.as_str()) => Some(rule.id.clone()),
                        _ => None,
                    })
                    .filter(|id| {
                        !existing_ids.contains(&id.to_ascii_lowercase())
                            && !ledger.email_rules.iter().any(|(z, prior)| z == zone_id && prior.eq_ignore_ascii_case(id))
                    })
                    .ok_or_else(|| bad(format!("Cloudflare did not confirm a new literal rule for {address} to {worker}; inspect the dashboard before planning again")))?;
                ledger.email_rules.push((zone_id.clone(), id));
                format!("literal rule {address} sends to {worker}")
            }
            // Dehydrating (docs/plans/data-dehydrate.md): only the store's own bucket, only for
            // the report the record was verified with; the plan re-read the bucket's count and
            // newest upload just now, and the approval binds them.
            Step::EmptyDataBucket { bucket, report, .. } => {
                dehydrating(instance, &name, bucket, report)?;
                // Kept even if emptying stops part way, so the next plan resumes it.
                ledger.dehydrating = Some(report.clone());
                let b = pigeon_core::r2::Bucket {
                    name: bucket.clone(),
                    jurisdiction: None,
                };
                let keys = pigeon_core::r2::list_with(t, acc, &b, "").await?;
                let count = keys.len();
                pigeon_core::r2::put_in_batches(keys, |key| {
                    let b = &b;
                    async move { pigeon_core::r2::delete_with(t, acc, b, &key).await }
                })
                .await?;
                format!("deleted {count} objects of bucket {bucket}")
            }
            Step::DeleteDataBucket { bucket } => {
                let report = crate::data_store::dehydrate(instance)
                    .and_then(|d| d.report.as_ref())
                    .map(|r| r.digest.clone())
                    .unwrap_or_default();
                dehydrating(instance, &name, bucket, &report)?;
                if ledger.dehydrating.as_deref() != Some(report.as_str()) {
                    return Err(bad(
                        "the bucket was not emptied for this report: plan again",
                    ));
                }
                let path = format!("/accounts/{acc}/r2/buckets/{bucket}");
                if get(t, &path).await?.is_some() {
                    call(t, Method::Delete, &path, None).await?;
                }
                format!("deleted bucket {bucket}")
            }
            Step::MarkDehydrated { report, manifest } => {
                let Some(current) = crate::data_store::dehydrate(instance) else {
                    return Err(bad("the store is no longer being dehydrated: plan again"));
                };
                dehydrating(instance, &name, &name, report)?;
                let next = crate::data_store::with_dehydrate(
                    instance,
                    Some(crate::data_store::Dehydrate {
                        state: pigeon_ingest::dehydrate::State::Dehydrated,
                        since_ms: current.since_ms,
                        report: current.report.clone().map(|r| {
                            crate::data_store::DehydrateReport {
                                manifest: Some(manifest.clone()),
                                ..r
                            }
                        }),
                    }),
                );
                crate::data_dehydrate::save(a.env, instance, &next).await?;
                format!(
                    "recorded the store as dehydrated; manifest {} (digest {})",
                    manifest.index, manifest.digest
                )
            }
            Step::AddDestination { email } => {
                call(
                    t,
                    Method::Post,
                    &format!("/accounts/{acc}/email/routing/addresses"),
                    Some(&json!({ "email": email })),
                )
                .await?;
                format!("added forward destination {email}; Cloudflare emailed it a link")
            }
            other => {
                return Err(bad(format!(
                    "not a data step: {:?}",
                    plan::describe(std::slice::from_ref(other))
                )));
            }
        };
        plan::record(ledger, step);
        done.push(line);
    }
    Ok(done)
}

/// Refuses a deletion step that is not the store's own bucket, or not for the report the
/// record was verified with.
fn dehydrating(instance: &Instance, store: &str, bucket: &str, report: &str) -> Result<()> {
    let verified = crate::data_store::dehydrate(instance).is_some_and(|d| {
        d.state == pigeon_ingest::dehydrate::State::Verified
            && d.report.as_ref().is_some_and(|r| r.digest == report)
    });
    if bucket != store
        || !verified
        || instance.account == crate::instances::record::AccountRef::Home
    {
        return Err(bad(
            "the store's approved dehydration changed, or the step names another bucket: plan again",
        ));
    }
    Ok(())
}

async fn migrate(
    db: &AccountD1<'_>,
    available: &[&datastore::Migration],
    migrations: &[String],
) -> std::result::Result<(), String> {
    datastore::PacedD1::query(
        db,
        &Statement {
            sql: datastore::MIGRATIONS_TABLE.into(),
            params: Vec::new(),
        },
    )
    .await?;
    let at = now();
    for m in available
        .iter()
        .filter(|m| migrations.iter().any(|id| id == m.id))
    {
        // 0013 runs on a multi-GB catalog right after its drain has used D1's
        // resource window: its statements (all safe to repeat) wait out a 7429.
        let compact = m.id == pigeon_ingest::browse_run::MIGRATION;
        if compact {
            datastore::drain_legacy_history(db, datastore::LEGACY_CLEAR_BATCHES).await?;
        }
        for (position, statement) in datastore::migration_statements(m, &at).iter().enumerate() {
            let result = if compact {
                datastore::d1_paced(db, statement, 0).await
            } else {
                datastore::PacedD1::query(db, statement).await
            };
            result.map_err(|error| {
                format!("migration {} statement {}: {error}", m.id, position + 1)
            })?;
        }
    }
    Ok(())
}

/// Check deletion state before offering or consuming an owner cleanup approval.
pub(super) async fn observe_archive_maintenance(
    token: &str,
    account_id: &str,
    seen: &mut SeenData,
) -> Result<()> {
    if let Some(db) = seen.database.as_deref()
        && seen.tables.iter().any(|table| table == "archive_deletions")
    {
        seen.archive_deletion_active = datastore::d1_exists(
            &d1(
                token,
                account_id,
                db,
                &datastore::archive_deletion_active_query(),
            )
            .await?,
            "active",
        )
        .map_err(bad)?;
        seen.archive_maintenance_held = datastore::d1_exists(
            &d1(
                token,
                account_id,
                db,
                &datastore::archive_maintenance_query(),
            )
            .await?,
            "held",
        )
        .map_err(bad)?;
    }
    Ok(())
}

fn now() -> String {
    String::from(worker::js_sys::Date::new_0().to_iso_string())
}

/// The store's D1 id: the one made in this apply, else looked up by name.
pub(crate) async fn database_id(
    t: &str,
    acc: &str,
    name: &str,
    made: &mut Option<String>,
) -> Result<String> {
    if let Some(id) = made {
        return Ok(id.clone());
    }
    let id = find_database(t, acc, name)
        .await?
        .ok_or_else(|| bad(format!("D1 database {name} is not there")))?;
    *made = Some(id.clone());
    Ok(id)
}

async fn find_database(t: &str, acc: &str, name: &str) -> Result<Option<String>> {
    let dbs = call(
        t,
        Method::Get,
        &format!("/accounts/{acc}/d1/database?name={name}"),
        None,
    )
    .await?;
    Ok(dbs
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["name"].as_str() == Some(name))
        .and_then(|d| d["uuid"].as_str())
        .map(str::to_string))
}

async fn database_bytes(t: &str, acc: &str, id: &str) -> Option<u64> {
    get(t, &format!("/accounts/{acc}/d1/database/{id}"))
        .await
        .ok()
        .flatten()
        .and_then(|db| db["file_size"].as_u64())
}

/// Probe the observed database directly. Older Workers and providers without page
/// accounting can still plan using the reported allocation.
async fn database_used_bytes(token: &str, account: &str, id: &str, allocated: u64) -> Option<u64> {
    use pigeon_ingest::datastore_stats::{PAGE_PRAGMAS, PageStats};

    let results = call(
        token,
        Method::Post,
        &format!("/accounts/{account}/d1/database/{id}/query"),
        Some(&json!({ "sql": PAGE_PRAGMAS.join("; ") })),
    )
    .await
    .ok()?;
    let field = |i: usize, key: &str| {
        let reply = results.get(i)?;
        let meta = reply.get("meta")?;
        if reply["success"].as_bool() != Some(true)
            || meta["size_after"].as_u64() != Some(allocated)
        {
            return None;
        }
        reply["results"].get(0)?.get(key)?.as_u64()
    };
    PageStats::validated(
        allocated,
        field(0, "page_count")?,
        field(1, "page_size")?,
        field(2, "freelist_count")?,
    )
    .map(|pages| pages.used_bytes)
}

async fn database_inventory(t: &str, acc: &str, id: &str) -> Result<(Vec<String>, Vec<String>)> {
    let tables = d1(
        t,
        acc,
        id,
        &Statement {
            sql: "SELECT name FROM sqlite_master WHERE type = 'table'".into(),
            params: Vec::new(),
        },
    )
    .await?
    .iter()
    .filter_map(|r| r["name"].as_str().map(str::to_string))
    .collect::<Vec<_>>();
    let applied = if tables.iter().any(|t| t == "migrations") {
        d1(
            t,
            acc,
            id,
            &Statement {
                sql: "SELECT id FROM migrations".into(),
                params: Vec::new(),
            },
        )
        .await?
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect()
    } else {
        Vec::new()
    };
    Ok((tables, applied))
}

async fn data_worker_settings(t: &str, acc: &str, name: &str) -> Result<Option<Value>> {
    get(
        t,
        &format!("/accounts/{acc}/workers/scripts/{name}/settings"),
    )
    .await
}

fn catalog_binding(settings: &Value) -> Option<&str> {
    d1_binding(settings, "CATALOG")
}

fn d1_binding<'a>(settings: &'a Value, name: &str) -> Option<&'a str> {
    let binding = settings["bindings"]
        .as_array()?
        .iter()
        .find(|b| b["name"] == name && b["type"] == "d1")?;
    binding["database_id"]
        .as_str()
        .or_else(|| binding["id"].as_str())
}

/// Run under the account's write reservation, which also serializes cleanup starts. While
/// a cleanup is live it owns archive maintenance, including recovery of an interrupted tick.
pub(super) async fn require_catalog_cleanup_inactive(
    env: &Env,
    instance: &Instance,
    account: &Account,
) -> Result<()> {
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The account is not linked."))?;
    let name = crate::data_store::store_name(instance);
    let settings = data_worker_settings(token, &account.id, &name).await?;
    if settings.as_ref().and_then(catalog_binding).is_some()
        && crate::data_store::catalog_cleanup_status(env, instance, None)
            .await?
            .is_some_and(|status| status.active())
    {
        return Err(bad(super::data_plan::CATALOG_CLEANUP_RUNNING));
    }
    Ok(())
}

pub(crate) async fn verify_catalog_runtime(env: &Env, instance: &Instance) -> Result<()> {
    let sizes = crate::data_store::database_sizes(env, instance).await?;
    if sizes["catalog"]["bytes"].as_u64().is_none() {
        return Err(bad(
            "the deployed Data Worker did not confirm its catalog database; verify cutover before catalog maintenance",
        ));
    }
    Ok(())
}

/// The modules of `built`, read from the platform's own account and checked against its
/// digest: `(name, content type, bytes)`, in order.
pub async fn modules(parent: &Account, built: &Artifact) -> Result<Vec<(String, String, Vec<u8>)>> {
    let bucket = pigeon_core::r2::Bucket {
        name: data_plan::ARTIFACT_BUCKET.into(),
        jurisdiction: None,
    };
    let mut parts = Vec::new();
    for m in &built.modules {
        let bytes = pigeon_core::r2::get(
            parent,
            &bucket,
            &data_plan::module_key(&built.digest, &m.name),
        )
        .await?
        .ok_or_else(|| bad(format!("module {} of the build is missing", m.name)))?;
        parts.push((m.name.clone(), m.content_type.clone(), bytes));
    }
    let named: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(n, _, b)| (n.as_str(), b.as_slice()))
        .collect();
    if data_plan::artifact_digest(&named) != built.digest {
        return Err(bad(
            "the build's modules do not match its digest; nothing was uploaded",
        ));
    }
    Ok(parts)
}

/// A new `DATA_KEY`.
fn new_key() -> Result<String> {
    Ok(pigeon_core::sign::hex(
        pigeon_core::webauthn::random()?.as_bytes(),
    ))
}

/// The account's workers.dev subdomain.
async fn account_subdomain(token: &str, acc: &str) -> Result<String> {
    let sub = call(
        token,
        Method::Get,
        &format!("/accounts/{acc}/workers/subdomain"),
        None,
    )
    .await?;
    sub["subdomain"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| bad("the account has no workers.dev subdomain"))
}

/// Keeps the store's key and URL in the Directory, where `data_store::reach` reads them.
async fn keep_reach(env: &Env, instance: &Instance, key: String, url: String) -> Result<()> {
    for (k, v) in [
        (crate::data_store::key_setting(&instance.id), key),
        (crate::data_store::url_setting(&instance.id), url),
    ] {
        directory(
            env,
            "setting.put",
            json!({ "key": k, "value": v, "ttl_ms": KEPT_MS }),
        )
        .await?;
    }
    Ok(())
}

/// What an inline store's upload needs (docs/plans/linked-data.md, decisions 4 and 5).
pub struct Inline<'a> {
    pub env: &'a Env,
    /// The platform's own account, which holds the builds.
    pub parent: &'a Account,
    /// The linked account, with its link's token as bearer.
    pub account: &'a Account,
    pub instance: &'a Instance,
    /// The instance Worker.
    pub worker: &'a str,
    /// The site module, as an instance without a store has it (redirects included).
    pub site: &'a str,
    /// The site's bindings.
    pub bindings: &'a [pigeon_core::workers::Binding],
    pub data: &'a plan::InlineData,
}

/// Uploads the instance Worker with its data store inline: the composing module as
/// `worker.js`, the site module as `site.js` and the data Worker's build, with the site's
/// bindings and the store's (`DATA`, `DB`, `INSTANCE` and a new `DATA_KEY`). Keeps the key and
/// the Worker's workers.dev URL in the Directory; the plan's `EnableWorkersDev` turns that
/// address on.
pub async fn upload_inline(i: &Inline<'_>) -> Result<()> {
    if i.data.mail_import != crate::data_store::mail_import_enabled(i.instance)
        || i.data.mail_import_audit.as_deref()
            != crate::data_store::mail_import_audit_bucket(i.instance)
    {
        return Err(bad(
            "the approved historical mail import setting changed: plan again",
        ));
    }
    let token = i
        .account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("the instance's account is not a linked one"))?;
    let acc = i.account.id.as_str();
    let built = artifact(i.parent)
        .await?
        .filter(|b| b.digest == i.data.artifact)
        .ok_or_else(|| bad("the approved build is no longer the newest: plan again"))?;
    let data_modules = modules(i.parent, &built).await?;
    if data_modules
        .iter()
        .any(|(n, _, _)| n == INLINE_MAIN || n == INLINE_SITE)
    {
        return Err(bad(
            "the data Worker's build names a module worker.js or site.js; nothing was uploaded",
        ));
    }
    let mut database = None;
    let db = database_id(token, acc, &i.data.database, &mut database).await?;
    let key = new_key()?;
    let site = pigeon_core::workers::metadata(super::plan::COMPATIBILITY_DATE, i.bindings);
    let slot = crate::data_store::b2_slot(i.instance);
    let backup = crate::data_store::backup(i.instance);
    let audit_bucket = if backup.is_some() || i.data.mail_import_audit.is_some() {
        Some(crate::data_store::verify_data_jobs_audit(i.account, i.instance).await?)
    } else {
        None
    };
    let secrets_store = if backup.is_some() {
        Some(
            crate::secrets::linked_store(i.account)
                .await?
                .ok_or_else(|| bad("The linked instance's Secrets Store disappeared."))?,
        )
    } else {
        None
    };
    let mut data = data_plan::worker_metadata(
        INLINE_MAIN,
        &data_plan::WorkerBindings {
            instance: &i.instance.id,
            bucket: &i.data.bucket,
            database_id: &db,
            catalog_id: None,
            data_key: &key,
            backup: backup
                .zip(secrets_store.as_deref())
                .map(|(b, store)| (b, store, slot.as_str())),
            mail_import: i.data.mail_import,
        },
    );
    data_plan::bind_backup_audit(&mut data, i.instance);
    data_plan::bind_backup_inventory(&mut data, i.instance, i.data.backup_config.as_deref());
    if let Some(bucket) = audit_bucket {
        data_plan::bind_jobs_audit(&mut data, bucket);
    }
    let mut bindings = site["bindings"].as_array().cloned().unwrap_or_default();
    bindings.extend(data["bindings"].as_array().cloned().unwrap_or_default());
    let metadata = json!({
        "main_module": INLINE_MAIN,
        "compatibility_date": super::plan::COMPATIBILITY_DATE,
        "bindings": bindings,
    });
    let js = "application/javascript+module".to_string();
    let mut parts = vec![
        (
            INLINE_MAIN.to_string(),
            js.clone(),
            plan::data_inline_module(&built.main).into_bytes(),
        ),
        (INLINE_SITE.to_string(), js, i.site.as_bytes().to_vec()),
    ];
    parts.extend(data_modules);
    let boundary = pigeon_core::workers::boundary_from(&pigeon_core::webauthn::random()?);
    let body = data_plan::multipart(&boundary, &metadata, &parts);
    let ctype = pigeon_core::workers::content_type(&boundary);
    let worker = i.worker;
    call_raw(
        token,
        Method::Put,
        &format!("/accounts/{acc}/workers/scripts/{worker}"),
        Some((&ctype, body)),
    )
    .await
    .map_err(|_| {
        bad(format!(
            "uploading Worker {worker} with its data store failed"
        ))
    })?;
    let url = plan::upstream_for(worker, &account_subdomain(token, acc).await?);
    keep_reach(i.env, i.instance, key, url).await
}

/// The inline Worker's main module and its site module, by name.
const INLINE_MAIN: &str = "worker.js";
const INLINE_SITE: &str = "site.js";

struct UploadOptions<'a> {
    catalog_id: Option<&'a str>,
    backup: bool,
    /// The backup rescan whose inventory generation the upload binds (0: the first).
    backup_rescan: u32,
    /// The store's dehydrate binding (`data_plan::bind_dehydrate`).
    dehydrate: Option<pigeon_ingest::dehydrate::Binding>,
    /// The approved Data export (`data_plan::bind_export`).
    export: Option<&'a pigeon_ingest::export::Binding>,
    ingest_runtime: Option<&'a pigeon_ingest::container_job::Runtime>,
    publisher: Option<&'a super::data_publisher::Publisher>,
    /// The fingerprint the publisher must have now (`data_mint::expected`).
    expected: Option<String>,
    scaleway_compute: Option<&'a crate::ingest::scaleway_compute::Registry>,
    digitalocean_compute: Option<&'a crate::ingest::digitalocean_compute::Registry>,
}

/// Uploads the data Worker from `built` (each module checked against its digest), with a new
/// `DATA_KEY` kept in the Directory; turns on its workers.dev address and keeps its URL.
async fn upload(
    a: &Apply<'_>,
    instance: &Instance,
    name: &str,
    built: &Artifact,
    database_id: &str,
    options: UploadOptions<'_>,
) -> Result<()> {
    let UploadOptions {
        catalog_id,
        backup,
        backup_rescan,
        dehydrate,
        export,
        ingest_runtime,
        publisher,
        expected,
        scaleway_compute,
        digitalocean_compute,
    } = options;
    let account = Account {
        id: a.account_id.to_string(),
        parent: String::new(),
        secrets_store: a.secrets_store.to_string(),
        bearer: Some(a.token.to_string()),
        token_ledger: None,
    };
    super::data_publisher::verify(&account, instance, name, publisher, expected.as_deref()).await?;
    // The backup's receipts and the export's progress and report go to the Jobs audit.
    let audit_bucket = if ((backup || export.is_some())
        && instance.account != crate::instances::record::AccountRef::Home)
        || crate::data_store::mail_import_audit_bucket(instance).is_some()
    {
        Some(crate::data_store::verify_data_jobs_audit(&account, instance).await?)
    } else {
        None
    };
    let parts = modules(a.parent, built).await?;
    let key = new_key()?;
    let slot = crate::data_store::b2_slot(instance);
    let settings = crate::data_store::settings(instance);
    let bindings = data_plan::WorkerBindings {
        instance: &instance.id,
        bucket: name,
        database_id,
        catalog_id,
        data_key: &key,
        mail_import: crate::data_store::mail_import_enabled(instance),
        backup: settings
            .and_then(|s| s.backup.as_ref())
            .filter(|_| backup)
            .map(|b| (b, a.secrets_store, slot.as_str())),
    };
    let mut metadata = data_plan::worker_metadata(&built.main, &bindings);
    if let Some(publisher) = publisher {
        super::data_publisher::bind(&mut metadata, publisher)?;
    }
    let owned_sources =
        crate::ingest::connections::owned_bindings_for_account(instance, a.account_id)?;
    if !owned_sources.is_empty()
        && let Some(group) = super::tenancy::group(a.env, a.account_id).await?
        && group.checks_incumbent_secrets(instance)
    {
        let settings = data_worker_settings(a.token, a.account_id, name).await?;
        for source in &owned_sources {
            let provider_id =
                source_slot(a.token, a.account_id, a.secrets_store, &source.slot).await?;
            if !provider_id.as_deref().is_some_and(|id| {
                group.owns_source_slot(
                    instance,
                    a.secrets_store,
                    &source.slot,
                    id,
                    name,
                    settings.as_ref(),
                )
            }) {
                return Err(bad(format!(
                    "The source slot {} has no matching reviewed ownership.",
                    source.slot
                )));
            }
        }
    }
    data_plan::bind_owned_ingest_sources(&mut metadata, &owned_sources, a.secrets_store);
    data_plan::bind_backup_audit(&mut metadata, instance);
    data_plan::bind_backup_inventory(
        &mut metadata,
        instance,
        data_plan::queue_generation_at(instance, backup_rescan).as_deref(),
    );
    if let Some(bucket) = audit_bucket {
        data_plan::bind_jobs_audit(&mut metadata, bucket);
    }
    data_plan::bind_dehydrate(&mut metadata, dehydrate);
    data_plan::bind_export(
        &mut metadata,
        export,
        a.secrets_store,
        &crate::data_store::export_slot(instance),
    );
    if let Some(compute) = scaleway_compute {
        crate::ingest::scaleway_compute::verify_registry(&account, &instance.id, compute).await?;
        compute.bind(&mut metadata, &instance.id)?;
    }
    if let Some(compute) = digitalocean_compute {
        crate::ingest::digitalocean_compute::verify_registry(&account, &instance.id, compute)
            .await?;
        compute.bind(&mut metadata, &instance.id)?;
    }
    let (t, acc) = (a.token, a.account_id);
    if let Some(runtime) = ingest_runtime {
        let origin = format!("https://{}", a.env.var("PLATFORM_HOST")?);
        let migration = data_ingest_runtime::prepare(t, acc, name, runtime).await?;
        data_ingest_runtime::bind(&mut metadata, name, &origin, runtime, migration);
    } else if catalog_id.is_some() {
        let migration = data_ingest_runtime::prepare_jobs(t, acc, name).await?;
        data_ingest_runtime::bind_jobs(&mut metadata, migration);
    }
    let boundary = pigeon_core::workers::boundary_from(&pigeon_core::webauthn::random()?);
    let body = data_plan::multipart(&boundary, &metadata, &parts);
    let ctype = pigeon_core::workers::content_type(&boundary);
    call_raw(
        t,
        Method::Put,
        &format!("/accounts/{acc}/workers/scripts/{name}"),
        Some((&ctype, body)),
    )
    .await
    .map_err(|_| bad(format!("uploading data Worker {name} failed")))?;
    call(
        t,
        Method::Post,
        &format!("/accounts/{acc}/workers/scripts/{name}/subdomain"),
        Some(&json!({ "enabled": true })),
    )
    .await?;
    let url = plan::upstream_for(name, &account_subdomain(t, acc).await?);
    keep_reach(a.env, instance, key, url).await
}

/// How long the store's key and URL are kept in the Directory: a century.
const KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;
