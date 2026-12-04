//! Read-only provider evidence for adopting an existing linked account into shared tenancy.
//! Provider configuration and recipients are never returned: the reviewed evidence pins digests.
use std::collections::{BTreeMap, BTreeSet};

use pigeon_core::{
    Account,
    cloudflare::{call, call_with},
    oauth::hash,
    r2, site_publish, workers,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Error, Method, Result};

use crate::instances::{
    plan::{Ledger, SITE_BINDING},
    record::{Instance, Target},
    site_mount,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Evidence {
    pub workers: Vec<WorkerEvidence>,
    pub buckets: Vec<BucketEvidence>,
    pub domains: Vec<DomainEvidence>,
    pub zones: Vec<ZoneEvidence>,
    pub databases: Vec<NamedEvidence>,
    pub queues: Vec<NamedEvidence>,
    pub email_destinations_digest: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkerEvidence {
    pub name: String,
    pub deployment_id: String,
    pub config_digest: String,
    pub workers_dev: bool,
    pub previews_enabled: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BucketEvidence {
    pub name: String,
    pub jurisdiction: Option<String>,
    pub created_at: String,
    pub live_release: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DomainEvidence {
    pub hostname: String,
    pub provider_id: String,
    pub zone_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ZoneEvidence {
    pub name: String,
    pub zone_id: String,
    pub worker_routes_digest: String,
    pub email_routing_enabled: bool,
    pub email_routing_digest: String,
    pub email_mx_digest: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NamedEvidence {
    pub name: String,
    pub provider_id: String,
}

fn bad(reason: &str) -> Error {
    Error::RustError(reason.into())
}

fn id(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| workers::valid_segment(value))
}

fn provider_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        value.len() == 32
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn require_names(names: impl IntoIterator<Item = impl AsRef<str>>) -> Result<()> {
    if names
        .into_iter()
        .all(|name| workers::valid_segment(name.as_ref()))
    {
        Ok(())
    } else {
        Err(bad("A ledger resource has an invalid provider name."))
    }
}

fn digest_unordered(values: &[Value]) -> String {
    let mut normalized: Vec<_> = values.iter().map(Value::to_string).collect();
    normalized.sort_unstable();
    hash(&json!(normalized).to_string())
}

/// The provider must show the exact binding, not just a script that uses the approved name.
pub fn expected_binding(settings: &Value, binding: &str, kind: &str, identity: &str) -> bool {
    let Some(bindings) = settings["bindings"].as_array() else {
        return false;
    };
    let mut named = bindings.iter().filter(|entry| entry["name"] == binding);
    let Some(entry) = named.next() else {
        return false;
    };
    if named.next().is_some() || entry["type"] != kind {
        return false;
    }
    match kind {
        "r2_bucket" => entry["bucket_name"] == identity,
        "d1" => match (entry["id"].as_str(), entry["database_id"].as_str()) {
            (Some(a), Some(b)) => a == identity && b == identity,
            (Some(value), None) | (None, Some(value)) => value == identity,
            (None, None) => false,
        },
        _ => false,
    }
}

/// Only an exact attachment on the verified zone and production Worker is adoptable.
pub fn exact_domain(
    hostname: &str,
    worker: &str,
    zone_id: &str,
    observed: &[Value],
) -> Result<DomainEvidence> {
    let [domain] = observed else {
        return Err(bad(
            "A reviewed hostname has no unique custom-domain attachment.",
        ));
    };
    if domain["hostname"] != hostname
        || domain["service"] != worker
        || domain["zone_id"] != zone_id
        || domain["environment"] != "production"
    {
        return Err(bad(
            "A reviewed hostname does not attach the approved Worker and zone.",
        ));
    }
    let provider_id =
        id(&domain["id"]).ok_or_else(|| bad("A custom domain has no provider identity."))?;
    Ok(DomainEvidence {
        hostname: hostname.into(),
        provider_id: provider_id.into(),
        zone_id: zone_id.into(),
    })
}

/// Exact account and zone ownership as reported by Cloudflare.
pub fn exact_zone(wanted_account: &str, name: &str, observed: &Value) -> Result<String> {
    let Some([zone]) = observed.as_array().map(Vec::as_slice) else {
        return Err(bad("A reviewed DNS zone is missing or ambiguous."));
    };
    if zone["name"] != name || zone["account"]["id"] != wanted_account || zone["status"] != "active"
    {
        return Err(bad(
            "A reviewed DNS zone is not active under the linked account.",
        ));
    }
    provider_id(&zone["id"])
        .map(str::to_owned)
        .ok_or_else(|| bad("A DNS zone has no exact provider identity."))
}

async fn get(token: &str, path: &str) -> Result<Value> {
    call(token, Method::Get, path, None)
        .await
        .map_err(|error| read_error(path, &error))
}

fn read_error(path: &str, error: &Error) -> Error {
    let diagnostic = error.to_string();
    let status = diagnostic.split(": ").find_map(|part| {
        let status = part.parse::<u16>().ok()?;
        (400..600).contains(&status).then_some(status)
    });
    let path = path.split('?').next().unwrap_or(path);
    match status {
        Some(status) => bad(&format!(
            "Cloudflare GET {path} could not be verified (HTTP {status})."
        )),
        None => bad(&format!("Cloudflare GET {path} could not be verified.")),
    }
}

async fn optional(token: &str, path: &str) -> Result<Option<Value>> {
    match call(token, Method::Get, path, None).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.to_string().contains(": 404:") => Ok(None),
        Err(error) => Err(read_error(path, &error)),
    }
}

pub(crate) async fn listed(token: &str, path: &str) -> Result<Vec<Value>> {
    let join = if path.contains('?') { '&' } else { '?' };
    let mut rows = Vec::new();
    // Request through the first short/empty page, rather than claiming a truncated list.
    // One extra request is harmless when the object count is exactly divisible by the page size.
    for page in 1..=20 {
        let value = get(token, &format!("{path}{join}page={page}&per_page=50")).await?;
        let Value::Array(values) = value else {
            return Err(bad(
                "Cloudflare returned an unrecognized reviewed inventory.",
            ));
        };
        let count = values.len();
        rows.extend(values);
        if count < 50 {
            return Ok(rows);
        }
    }
    Err(bad(
        "Cloudflare inventory exceeded the conversion review limit.",
    ))
}

/// Verify an owned catch-all and keep only a deterministic digest of routing rules.
pub fn mail_evidence(
    routing: Option<&Value>,
    catch_all: Option<&Value>,
    rules: &[Value],
    owned_worker: Option<&str>,
) -> Result<(bool, String)> {
    let enabled = match routing {
        Some(value) => value["enabled"]
            .as_bool()
            .ok_or_else(|| bad("Email Routing enablement could not be verified."))?,
        None => false,
    };
    if enabled
        && catch_all
            .and_then(|rule| rule["enabled"].as_bool())
            .is_none()
    {
        return Err(bad(
            "The active Email Routing catch-all could not be verified.",
        ));
    }
    if let Some(worker) = owned_worker {
        let owned = catch_all.is_some_and(|rule| {
            let Some([matcher]) = rule["matchers"].as_array().map(Vec::as_slice) else {
                return false;
            };
            let Some([action]) = rule["actions"].as_array().map(Vec::as_slice) else {
                return false;
            };
            rule["enabled"] == true
                && matcher["type"] == "all"
                && action["type"] == "worker"
                && action["value"] == json!([worker])
        });
        if !enabled || !owned {
            return Err(bad(
                "A ledger-owned Email Routing catch-all no longer targets the owned Worker.",
            ));
        }
    }
    Ok((
        enabled,
        hash(&json!([routing, catch_all, digest_unordered(rules)]).to_string()),
    ))
}

/// Pin the exact apex MX records used by an enabled Cloudflare Email Routing zone.
pub fn mail_mx_digest(name: &str, records: &[Value]) -> Result<String> {
    const CLOUDFLARE: &[&str] = &[
        "route1.mx.cloudflare.net",
        "route2.mx.cloudflare.net",
        "route3.mx.cloudflare.net",
    ];
    let exact = records.iter().all(|record| {
        record["type"] == "MX"
            && record["name"] == name
            && record["priority"].is_u64()
            && record["content"]
                .as_str()
                .is_some_and(|host| !host.is_empty())
    });
    let managed = records.iter().any(|record| {
        record["content"].as_str().is_some_and(|host| {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            CLOUDFLARE.contains(&host.as_str())
        })
    });
    if !exact || !managed {
        return Err(bad(
            "The active Email Routing zone's exact MX records could not be verified.",
        ));
    }
    Ok(digest_unordered(records))
}

fn exact_named(name: &str, field: &str, observed: &[Value]) -> Result<NamedEvidence> {
    let mut items = observed.iter().filter(|item| item[field] == name);
    let Some(item) = items.next() else {
        return Err(bad(
            "A ledger-owned Cloudflare resource could not be found.",
        ));
    };
    if items.next().is_some() {
        return Err(bad("A ledger-owned Cloudflare resource is ambiguous."));
    }
    let provider_id = id(&item["uuid"])
        .or_else(|| id(&item["queue_id"]))
        .or_else(|| id(&item["id"]))
        .ok_or_else(|| bad("A ledger-owned resource has no provider identity."))?;
    Ok(NamedEvidence {
        name: name.into(),
        provider_id: provider_id.into(),
    })
}

async fn read_worker(token: &str, account_id: &str, name: &str) -> Result<(WorkerEvidence, Value)> {
    let base = format!("/accounts/{account_id}/workers/scripts/{name}");
    let settings = get(token, &format!("{base}/settings")).await?;
    let deployment = get(token, &format!("{base}/deployments")).await?;
    let active = &deployment["deployments"][0];
    let deployment_id = id(&active["id"])
        .ok_or_else(|| bad("An owned Worker has no confirmed active deployment."))?;
    let versions = active["versions"]
        .as_array()
        .filter(|v| {
            !v.is_empty()
                && v.iter().all(|version| {
                    id(&version["version_id"]).is_some() && version["percentage"].is_number()
                })
        })
        .ok_or_else(|| bad("An owned Worker's active versions could not be confirmed."))?;
    let route = get(token, &format!("{base}/subdomain")).await?;
    let workers_dev = route["enabled"]
        .as_bool()
        .ok_or_else(|| bad("An owned Worker's workers.dev state was not confirmed."))?;
    let previews_enabled = route["previews_enabled"].as_bool();
    let config_digest = hash(&json!([settings, digest_unordered(versions)]).to_string());
    Ok((
        WorkerEvidence {
            name: name.into(),
            deployment_id: deployment_id.into(),
            config_digest,
            workers_dev,
            previews_enabled,
        },
        settings,
    ))
}

async fn read_bucket(
    account: &Account,
    token: &str,
    name: &str,
    jurisdiction: Option<String>,
    site: bool,
) -> Result<BucketEvidence> {
    let bucket = r2::Bucket {
        name: name.into(),
        jurisdiction: jurisdiction.clone(),
    };
    let headers: Vec<_> = jurisdiction
        .as_deref()
        .map(|value| ("cf-r2-jurisdiction", value))
        .into_iter()
        .collect();
    let value = call_with(
        token,
        Method::Get,
        &format!("/accounts/{}/r2/buckets/{name}", account.id),
        &headers,
        None,
    )
    .await
    .map_err(|_| bad("Cloudflare could not verify an owned R2 bucket."))?;
    if value["name"] != name
        || match jurisdiction.as_deref() {
            Some(wanted) => value["jurisdiction"] != wanted,
            None => value["jurisdiction"]
                .as_str()
                .is_some_and(|j| j != "default"),
        }
    {
        return Err(bad(
            "An owned R2 bucket differs from the reviewed name or jurisdiction.",
        ));
    }
    let created_at = value["creation_date"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or_else(|| bad("An owned R2 bucket has no creation identity."))?;
    r2::require_private_bucket(account, &bucket).await?;
    let live_release = if site {
        r2::get_bounded_with(token, &account.id, &bucket, r2::LIVE, 128)
            .await?
            .map(|bytes| {
                let release = String::from_utf8(bytes)
                    .map_err(|_| bad("An owned R2 site has an invalid live release."))?;
                let release = release.trim();
                if !site_publish::is_release_id(release) {
                    return Err(bad("An owned R2 site has an invalid live release."));
                }
                Ok(release.to_owned())
            })
            .transpose()?
    } else {
        None
    };
    Ok(BucketEvidence {
        name: name.into(),
        jurisdiction,
        created_at: created_at.into(),
        live_release,
    })
}

async fn read_zone(
    account: &Account,
    token: &str,
    name: &str,
    owned_mail_worker: Option<&str>,
) -> Result<ZoneEvidence> {
    let zones = get(
        token,
        &format!("/zones?account.id={}&name={name}", account.id),
    )
    .await?;
    let zone_id = exact_zone(&account.id, name, &zones)?;
    let base = format!("/zones/{zone_id}/email/routing");
    let routing = optional(token, &base).await?;
    let catch_all = optional(token, &format!("{base}/rules/catch_all")).await?;
    let rules = if routing.is_some() {
        listed(token, &format!("{base}/rules")).await?
    } else {
        Vec::new()
    };
    let routes = get(token, &format!("/zones/{zone_id}/workers/routes")).await?;
    let routes = routes
        .as_array()
        .ok_or_else(|| bad("Cloudflare could not confirm the zone's Workers routes."))?;
    let (email_routing_enabled, email_routing_digest) = mail_evidence(
        routing.as_ref(),
        catch_all.as_ref(),
        &rules,
        owned_mail_worker,
    )?;
    let email_mx_digest = if email_routing_enabled {
        let records = listed(
            token,
            &format!("/zones/{zone_id}/dns_records?name={name}&type=MX"),
        )
        .await?;
        Some(mail_mx_digest(name, &records)?)
    } else {
        None
    };
    Ok(ZoneEvidence {
        name: name.into(),
        zone_id,
        worker_routes_digest: digest_unordered(routes),
        email_routing_enabled,
        email_routing_digest,
        email_mx_digest,
    })
}

/// Observe the incumbent's pre-existing footprint. Every provider call is GET, and this
/// function never requests an account token mint in place of the instance's linked OAuth.
pub(crate) async fn inspect(
    account: &Account,
    record: &Instance,
    ledger: &Ledger,
) -> Result<Evidence> {
    inspect_footprint(account, record, ledger, None).await
}

/// Re-review the applied ledger and retained zones, allowing the desired record to
/// contain yet-to-be-provisioned bindings, buckets and domains.
pub(crate) async fn reinspect(
    account: &Account,
    record: &Instance,
    ledger: &Ledger,
    retained_zones: &BTreeSet<String>,
) -> Result<Evidence> {
    inspect_footprint(account, record, ledger, Some(retained_zones)).await
}

async fn inspect_footprint(
    account: &Account,
    record: &Instance,
    ledger: &Ledger,
    retained_zones: Option<&BTreeSet<String>>,
) -> Result<Evidence> {
    let converting = retained_zones.is_none();
    let token = account
        .bearer
        .as_deref()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| bad("The incumbent needs its own linked OAuth credential."))?;
    if super::linked_id(record) != Some(account.id.as_str())
        || provider_id(&json!(account.id)).is_none()
    {
        return Err(bad(
            "The linked provider account differs from the reviewed record.",
        ));
    }
    let worker = record.worker.as_deref();
    if converting && worker.is_none() {
        return Err(bad("The incumbent has no reviewed Worker."));
    }
    let worker_names: BTreeSet<_> = ledger
        .workers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    let bucket_names: BTreeSet<_> = ledger
        .buckets
        .iter()
        .chain(ledger.jobs_audit_buckets.iter().filter(|_| !converting))
        .map(String::as_str)
        .collect();
    if converting
        && (worker.is_none_or(|name| !worker_names.contains(name))
            || record
                .sites
                .iter()
                .any(|site| !bucket_names.contains(site.bucket.as_str())))
    {
        return Err(bad(
            "The incumbent's Worker and site buckets must be recorded in its own ledger.",
        ));
    }
    require_names(
        worker_names
            .iter()
            .copied()
            .chain(bucket_names.iter().copied())
            .chain(ledger.databases.iter().map(String::as_str))
            .chain(ledger.queues.iter().map(String::as_str)),
    )?;
    let mut worker_evidence = Vec::new();
    let mut primary_settings = Value::Null;
    for &name in &worker_names {
        let (evidence, settings) = read_worker(token, &account.id, name).await?;
        if Some(name) == worker {
            primary_settings = settings;
        }
        worker_evidence.push(evidence);
    }
    if converting
        && (record
            .sites
            .iter()
            .find(|site| site.path_mount().is_none())
            .is_some_and(|site| {
                !expected_binding(&primary_settings, SITE_BINDING, "r2_bucket", &site.bucket)
            })
            || site_mount::configured(record).iter().any(|mount| {
                !expected_binding(
                    &primary_settings,
                    &mount.binding,
                    "r2_bucket",
                    &mount.bucket,
                )
            }))
    {
        return Err(bad(
            "The incumbent's live Worker does not bind its reviewed site bucket.",
        ));
    }
    let mut buckets = Vec::new();
    for name in &bucket_names {
        let site = record.sites.iter().find(|site| site.bucket == *name);
        buckets.push(
            read_bucket(
                account,
                token,
                name,
                site.and_then(|site| site.jurisdiction.clone()),
                site.is_some(),
            )
            .await?,
        );
    }
    let mut databases = Vec::new();
    for name in ledger.databases.iter().collect::<BTreeSet<_>>() {
        let data = listed(
            token,
            &format!("/accounts/{}/d1/database?name={name}", account.id),
        )
        .await?;
        databases.push(exact_named(name, "name", &data)?);
    }
    let mut queues = Vec::new();
    if !ledger.queues.is_empty() {
        let data = listed(token, &format!("/accounts/{}/queues", account.id)).await?;
        for name in ledger.queues.iter().collect::<BTreeSet<_>>() {
            queues.push(exact_named(name, "queue_name", &data)?);
        }
    }
    let owned_inline_data = primary_settings["bindings"]
        .as_array()
        .is_some_and(|bindings| {
            bindings
                .iter()
                .any(|b| b["name"] == "DATA" || b["name"] == "DB")
        });
    let data_name = crate::data_store::store_name(record);
    if converting
        && (owned_inline_data
            || crate::data_store::enabled(record) && crate::data_store::inline(record))
        && (!bucket_names.contains(data_name.as_str())
            || !expected_binding(&primary_settings, "DATA", "r2_bucket", &data_name)
            || !databases.iter().any(|db| {
                db.name == data_name
                    && expected_binding(&primary_settings, "DB", "d1", &db.provider_id)
            }))
    {
        return Err(bad(
            "The incumbent's inline Data bindings do not match its existing R2 and D1 ledger.",
        ));
    }
    let mut zones = Vec::new();
    let mail_worker = crate::data_store::worker(record);
    let mut zone_names: BTreeSet<String> = record
        .zones
        .iter()
        .chain(&ledger.email_zones)
        .cloned()
        .collect();
    if let Some(retained_zones) = retained_zones {
        for zone_id in retained_zones {
            if !super::cloudflare_id(zone_id) {
                return Err(bad("A reserved zone identity is invalid."));
            }
            let zone = get(token, &format!("/zones/{zone_id}")).await?;
            let name = zone["name"]
                .as_str()
                .ok_or_else(|| bad("A reserved zone no longer has a name."))?;
            if exact_zone(&account.id, name, &json!([zone.clone()]))? != *zone_id {
                return Err(bad(
                    "A reserved zone changed. Reconcile its ownership first.",
                ));
            }
            zone_names.insert(name.into());
        }
    }
    for name in &zone_names {
        if !workers::valid_hostname(name) {
            return Err(bad("A reviewed zone name is invalid."));
        }
        let owned_mail_worker = if ledger.email_zones.contains(name) {
            Some(
                mail_worker
                    .as_deref()
                    .ok_or_else(|| bad("A ledger-owned mail zone has no reviewed Worker."))?,
            )
        } else {
            None
        };
        zones.push(read_zone(account, token, name, owned_mail_worker).await?);
    }
    let mut hostnames: BTreeSet<_> = ledger.domains.iter().map(String::as_str).collect();
    let configured_hosts = record
        .sites
        .iter()
        .flat_map(|site| &site.targets)
        .filter_map(|target| match target {
            Target::Domain { hostname } | Target::PathMount { hostname, .. } => {
                Some(hostname.as_str())
            }
            _ => None,
        })
        .chain(
            record
                .redirects
                .iter()
                .map(|redirect| redirect.host.as_str()),
        );
    if converting
        && configured_hosts
            .clone()
            .any(|host| !hostnames.contains(host))
    {
        return Err(bad(
            "A configured custom domain is missing from the incumbent's ownership ledger.",
        ));
    }
    if converting {
        hostnames.extend(configured_hosts);
    }
    let zone_by_name: BTreeMap<_, _> = zones
        .iter()
        .map(|zone| (zone.name.as_str(), zone.zone_id.as_str()))
        .collect();
    let mut domain_ids = BTreeSet::new();
    let mut domains = Vec::new();
    for hostname in hostnames {
        let (_, zone_id) = zone_by_name
            .iter()
            .filter(|(zone, _)| hostname == **zone || hostname.ends_with(&format!(".{zone}")))
            .max_by_key(|(zone, _)| zone.len())
            .ok_or_else(|| {
                bad("A ledger custom domain is outside the incumbent's reviewed zones.")
            })?;
        let actual = workers::custom_domains(account, hostname).await?;
        let service = if converting {
            worker
        } else {
            actual
                .first()
                .and_then(|domain| domain["service"].as_str())
                .filter(|name| worker_names.contains(name))
        }
        .ok_or_else(|| {
            bad("An owned hostname no longer serves one of the incumbent's ledger Workers.")
        })?;
        let domain = exact_domain(hostname, service, zone_id, &actual)?;
        if !domain_ids.insert(domain.provider_id.clone()) {
            return Err(bad(
                "Two reviewed custom domains have the same provider identity.",
            ));
        }
        domains.push(domain);
    }
    let email_destinations_digest = if zones.iter().any(|zone| zone.email_routing_enabled) {
        Some(digest_unordered(
            &listed(
                token,
                &format!("/accounts/{}/email/routing/addresses", account.id),
            )
            .await?,
        ))
    } else {
        None
    };
    Ok(Evidence {
        workers: worker_evidence,
        buckets,
        domains,
        zones,
        databases,
        queues,
        email_destinations_digest,
    })
}
