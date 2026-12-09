//! The data store's and email's plan steps (docs/plans/email.md, "Plan steps"): worked out
//! from what the account has ([`SeenData`]) and pigeon's ledger, as `plan::plan` does for a
//! site. Pure: `data_apply` observes and applies.
//!
//! The DNS steps read the zone first: a live MX that is not Cloudflare's stops the plan; an old
//! provider's stale records are listed, one step each, as "stale, to replace"; nothing is
//! deleted that the plan does not show.

use pigeon_ingest::datastore::{self, EmailConfig};
use serde::Serialize;
use serde_json::json;

use super::plan::{InlineData, Ledger, PlatformOwned, Step};
use super::record::Instance;

/// One DNS record of the zone, as the account answers it.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct DnsRecord {
    pub id: String,
    /// The full name, such as `pigeon.dev` or `fm1._domainkey.pigeon.dev`.
    pub name: String,
    /// `MX`, `TXT`, `CNAME` and so on.
    pub kind: String,
    pub content: String,
}

/// A forward destination as the account has it.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct SeenDestination {
    pub email: String,
    pub verified: bool,
}

/// One exact recipient matcher and the rule carrying it. Include disabled and mixed-action
/// rules so neither can be mistaken for an unused address.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct SeenEmailRule {
    pub id: String,
    pub address: String,
    pub enabled: bool,
    /// Set only for a single literal matcher and a single Worker action with one target.
    pub worker: Option<String>,
}

/// The longest listed zone that equals `domain` or ends it at a DNS label boundary.
pub fn mail_zone<'a>(domain: &str, zones: &'a [String]) -> Option<&'a str> {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    zones
        .iter()
        .map(String::as_str)
        .filter_map(|name| {
            let zone = name.trim_end_matches('.').to_ascii_lowercase();
            (!zone.is_empty()
                && (domain == zone || domain.strip_suffix(&zone).is_some_and(|p| p.ends_with('.'))))
            .then_some((zone.len(), name))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, name)| name)
}

/// What the account has of the data store and the zone's mail, read before planning.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SeenData {
    pub bucket_exists: bool,
    /// The D1 database's id, when one by the store's name exists.
    pub database: Option<String>,
    /// Its tables.
    pub tables: Vec<String>,
    /// The migrations recorded in its `migrations` table.
    pub applied: Vec<String>,
    pub database_bytes: Option<u64>,
    pub database_used_bytes: Option<u64>,
    pub catalog: Option<String>,
    pub catalog_bytes: Option<u64>,
    pub catalog_used_bytes: Option<u64>,
    pub catalog_applied: Vec<String>,
    /// Archive maintenance state observed for a cleanup plan.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub archive_deletion_active: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub archive_maintenance_held: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub catalog_cleanup_supported: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub catalog_cleanup_active: bool,
    /// The provider ID in the Worker's current CATALOG binding.
    pub bound_catalog: Option<String>,
    pub worker_exists: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ingest_container: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scaleway_compute: Option<crate::ingest::scaleway_compute::Registry>,
    pub digitalocean_compute: Option<crate::ingest::digitalocean_compute::Registry>,
    /// The digest of the newest data Worker build pigeon holds, if any.
    pub artifact: Option<String>,
    /// The digest of the email configuration row, if there is one.
    pub config_digest: Option<String>,
    /// The account's queue names.
    pub queues: Vec<String>,
    /// The backup queue's consumers, each with its type and script (`queue_consumers`); any
    /// but the store's own Worker is a conflict the plan names.
    pub backup_consumers: Vec<QueueConsumer>,
    /// Whether the bucket already sends its events to the backup queue.
    pub notification: bool,
    /// Whether the backup's B2 key is set (`data_store::b2_slot`).
    pub backup_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<super::data_publisher::Publisher>,
    /// Whether the Data bucket's lifecycle aborts incomplete multipart uploads within 7 days
    /// (read only while a publisher applies).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multipart_lifecycle: bool,
    /// Earlier publisher slots of this instance, `(id, name)`, which a bound plan removes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_publisher_slots: Vec<(String, String)>,
    /// With `data.multipart_mint`: whether a token is due ([`super::data_mint::due`]), and
    /// the linked Secrets Store its credential goes to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mint_due: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint_store: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_slots: Vec<String>,
    /// The governing zone id, when it is in the account.
    pub zone_id: Option<String>,
    /// Whether this exact apex and provider zone ID are reserved to the tenant.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub owned_apex_mail: bool,
    /// The governing zone name, needed when mail is on a subdomain of that zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// Whether Cloudflare reports routing active for this exact subdomain. A zone-wide
    /// routing status is not evidence of subdomain routing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub subdomain_routing_enabled: bool,
    /// Literal rules in the governing zone; `None` means the list was not read in full.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_rules: Option<Vec<SeenEmailRule>>,
    /// The zone's records that matter to mail: MX, TXT and `_domainkey` CNAMEs.
    pub dns: Vec<DnsRecord>,
    pub routing_enabled: bool,
    /// The records Cloudflare says Email Routing adds to the zone when it is turned on (its MX,
    /// SPF and DKIM), read only while it is off; `content` of an MX carries its priority.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_dns: Vec<DnsRecord>,
    /// The Worker the catch-all rule sends to, when it is enabled with a Worker action.
    pub catch_all: Option<String>,
    /// Whether the catch-all is enabled with some other action (forward, drop).
    pub catch_all_other: bool,
    pub destinations: Vec<SeenDestination>,
    /// Whether the job audit bucket ingest needs exists (docs/plans/console-timeline.md, T13);
    /// `None` when it was not looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs_audit_bucket: Option<bool>,
    /// The account's workers.dev subdomain now, read beside the store's Worker; `None` when it
    /// (or the saved address) could not be read, and the plan then leaves the address alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_subdomain: Option<String>,
    /// The address core reaches the store at (`data_url:{instance}`), if one is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
    /// The store's dehydration as the account has it, read only while the record says
    /// `verified` (docs/plans/data-dehydrate.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dehydrate: Option<SeenDehydrate>,
}

/// What a `verified` store's deletion is decided on: the verify run's report from the Jobs
/// audit (`None` when it could not be read), and the bucket's object count and newest upload
/// now (none read when the bucket is gone).
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SeenDehydrate {
    pub report: Option<pigeon_ingest::dehydrate::Report>,
    pub objects: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_uploaded_ms: Option<u64>,
}

/// What a plan does about the store's dehydration (docs/plans/data-dehydrate.md).
#[derive(Clone, Debug, PartialEq)]
pub enum Dehydration {
    /// The store is not `verified`, or is already `dehydrated`: nothing to delete.
    None,
    /// `verified`, but the deletion cannot be planned: why.
    Stop(String),
    /// Delete the bucket: the steps that empty it (none once it is gone), delete it and mark
    /// the store; the upload without `DATA` follows them.
    Delete(Vec<Step>),
}

/// The deletion a `verified` store's plan includes, and only when the verify run's report is
/// the record's, proves the backup and is fresh: the bucket holds the count and newest upload
/// it saw. An apply that stopped part way resumes: the ledger names the report it started
/// emptying for, and the bucket has lost objects but gained none (or is gone).
pub fn dehydration(instance: &Instance, seen: &SeenData, ledger: &Ledger) -> Dehydration {
    use pigeon_ingest::dehydrate::{self, State};
    let Some(d) = crate::data_store::dehydrate(instance) else {
        return Dehydration::None;
    };
    if d.state != State::Verified {
        return Dehydration::None;
    }
    let verify_again = "verify again (`data_dehydrate_verify`), then plan";
    let Some(record_report) = &d.report else {
        return Dehydration::Stop(format!(
            "the record's verified dehydrate carries no report: {verify_again}"
        ));
    };
    let Some(seen_dehydrate) = &seen.dehydrate else {
        return Dehydration::Stop("the store's dehydration could not be read: plan again".into());
    };
    let Some(report) = &seen_dehydrate.report else {
        return Dehydration::Stop(format!(
            "the verify run's report could not be read from the Jobs audit: {verify_again}"
        ));
    };
    if report.digest() != record_report.digest || report.generation != record_report.generation {
        return Dehydration::Stop(format!(
            "the verify run's report is not the one the record was verified with: {verify_again}"
        ));
    }
    let Some(manifest) = report.manifest.clone().filter(|_| report.verified()) else {
        return Dehydration::Stop(format!(
            "the verify run's report does not prove the backup complete: {verify_again}"
        ));
    };
    let name = crate::data_store::store_name(instance);
    if !ledger.buckets.contains(&name) && seen.bucket_exists {
        return Dehydration::Stop(format!(
            "R2 bucket {name} was not created by pigeon, so pigeon does not delete it"
        ));
    }
    let started = ledger.dehydrating.as_deref() == Some(record_report.digest.as_str());
    let (objects, newest) = (seen_dehydrate.objects, seen_dehydrate.newest_uploaded_ms);
    let fresh = dehydrate::fresh(report, objects, newest);
    let resumes = started && !fresh && dehydrate::only_deleted_since(report, objects, newest);
    if seen.bucket_exists && !fresh && !resumes {
        return Dehydration::Stop(format!(
            "R2 bucket {name} changed since the backup was verified: it holds {objects} \
             object{} (newest {}), and the report saw {} (newest {}). {verify_again}",
            if objects == 1 { "" } else { "s" },
            newest.map_or("none".into(), dehydrate::ms_iso),
            report.r2_objects,
            report
                .newest_uploaded_ms
                .map_or("none".into(), dehydrate::ms_iso),
        ));
    }
    if !seen.bucket_exists && !started {
        return Dehydration::Stop(format!(
            "R2 bucket {name} is gone, and pigeon did not delete it: {verify_again}"
        ));
    }
    let mut steps = Vec::new();
    if seen.bucket_exists {
        steps.push(Step::EmptyDataBucket {
            bucket: name.clone(),
            objects,
            newest_uploaded_ms: newest,
            report: record_report.digest.clone(),
            verified_ms: report.finished_ms,
            manifest: manifest.digest.clone(),
            retain_until_ms: report.min_retain_until_ms,
            backup: manifest.bucket.clone(),
            databases: vec![name.clone(), datastore::catalog_name(&name)],
            resumes,
        });
        steps.push(Step::DeleteDataBucket {
            bucket: name.clone(),
        });
    }
    steps.push(Step::MarkDehydrated {
        report: record_report.digest.clone(),
        manifest,
    });
    Dehydration::Delete(steps)
}

/// One consumer of a queue, as the provider lists it: a Worker (with its script) or an HTTP
/// pull consumer, or another type the API names.
#[derive(Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct QueueConsumer {
    /// `worker`, `http_pull`, or another type as the API answers it.
    pub kind: String,
    /// The Worker's script name, when the consumer is a Worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
}

impl QueueConsumer {
    pub fn worker(script: &str) -> Self {
        Self {
            kind: "worker".into(),
            script: Some(script.into()),
        }
    }

    pub fn http_pull() -> Self {
        Self {
            kind: "http_pull".into(),
            script: None,
        }
    }

    /// Whether it is the Worker `script`.
    pub fn is_worker(&self, script: &str) -> bool {
        self.kind == "worker" && self.script.as_deref() == Some(script)
    }

    /// How the stop names it: `Worker tenant-a-old`, `an HTTP pull consumer`.
    pub fn describe(&self) -> String {
        match (self.kind.as_str(), self.script.as_deref()) {
            ("worker", Some(script)) => format!("Worker {script}"),
            ("worker", None) => "a Worker consumer with no script name".into(),
            ("http_pull", _) => "an HTTP pull consumer".into(),
            (kind, Some(script)) => format!("a {kind} consumer {script}"),
            (kind, None) => format!("a {kind} consumer"),
        }
    }
}

impl From<&str> for QueueConsumer {
    fn from(script: &str) -> Self {
        Self::worker(script)
    }
}

/// A queue's consumers from the provider's answer (`GET …/queues/{id}/consumers`): each
/// one's type and, for a Worker, its script (`script_name`, or the older `script`).
pub fn queue_consumers(answer: &serde_json::Value) -> Vec<QueueConsumer> {
    answer
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let script = c["script_name"]
                .as_str()
                .or_else(|| c["script"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let kind = c["type"]
                .as_str()
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if script.is_some() {
                        "worker"
                    } else {
                        "unknown"
                    }
                    .into()
                });
            QueueConsumer { kind, script }
        })
        .collect()
}

/// The stop for a backup queue read by anything but the store's Worker `worker`: it names
/// each consumer and where the person removes them. pigeon never removes one itself.
pub fn consumer_conflict(queue: &str, worker: &str, consumers: &[QueueConsumer]) -> String {
    let others: Vec<String> = consumers
        .iter()
        .filter(|c| !c.is_worker(worker))
        .map(QueueConsumer::describe)
        .collect();
    let names = match others.as_slice() {
        [] => "no other consumer".to_string(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    let them = if others.len() == 1 { "it" } else { "them" };
    format!(
        "read by {names}, not {worker}: remove {them} in the provider dashboard (Queues → \
         {queue} → Consumers), then plan again"
    )
}

/// Why the store's Worker `worker` must be uploaded again for core to reach it: the saved
/// address is missing, or is not its workers.dev address on the account's subdomain now (the
/// upload saves it again). `None` when it matches, or when the subdomain was not read.
pub fn reach_moved(seen: &SeenData, worker: &str) -> Option<String> {
    let url = super::plan::upstream_for(worker, seen.account_subdomain.as_deref()?);
    match seen.data_url.as_deref() {
        Some(saved) if saved == url => None,
        Some(_) => Some(format!(
            "The account's workers.dev address changed; re-upload to point core at {url}."
        )),
        None => Some(format!(
            "Core has no saved address for the data store; re-upload to point core at {url}."
        )),
    }
}

/// What the DNS review found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnsReview {
    /// MX records that are not Cloudflare's.
    pub foreign_mx: Vec<DnsRecord>,
    /// Old-provider records to replace, each with why.
    pub stale: Vec<(DnsRecord, String)>,
    /// Mail records kept as they are, each with why.
    pub kept: Vec<(DnsRecord, String)>,
}

/// Cloudflare's Email Routing MX hosts end with this.
const CLOUDFLARE_MX: &str = ".mx.cloudflare.net";

/// The old providers, by a mark in their record contents.
const PROVIDERS: &[(&str, &[&str])] = &[
    ("Fastmail", &["messagingengine.com", "fastmail"]),
    ("Proton", &["protonmail.ch", "proton.me", "protonmail"]),
];

fn provider_of(text: &str) -> Option<&'static str> {
    let t = text.to_ascii_lowercase();
    PROVIDERS
        .iter()
        .find(|(_, marks)| marks.iter().any(|m| t.contains(m)))
        .map(|(p, _)| *p)
}

/// Reviews the zone's mail records for `zone`: which MX are foreign, which old-provider
/// records are stale (an apex SPF naming Fastmail or Proton, their DKIM selectors, Proton's
/// verification TXT, a `_dmarc` reporting to either), which are kept.
pub fn dns_review(zone: &str, records: &[DnsRecord]) -> DnsReview {
    review_dns(zone, records, false)
}

fn review_dns(zone: &str, records: &[DnsRecord], subdomain: bool) -> DnsReview {
    let zone = zone.to_ascii_lowercase();
    let mut out = DnsReview::default();
    for r in records {
        let name = if subdomain {
            r.name.trim_end_matches('.').to_ascii_lowercase()
        } else {
            r.name.to_ascii_lowercase()
        };
        let kind = r.kind.to_ascii_uppercase();
        let content = r.content.trim().trim_matches('"').to_string();
        let lower = content.to_ascii_lowercase();
        let dkim = name.ends_with(&format!("._domainkey.{zone}"));
        let selector = name.split('.').next().unwrap_or("");
        match kind.as_str() {
            "MX" if lower.trim_end_matches('.').ends_with(CLOUDFLARE_MX) => out
                .kept
                .push((r.clone(), "Cloudflare's Email Routing MX".into())),
            "MX" => out.foreign_mx.push(r.clone()),
            "TXT" if name == zone && lower.starts_with("v=spf1") => match provider_of(&lower) {
                Some(p) => out
                    .stale
                    .push((r.clone(), format!("SPF that authorises {p}"))),
                None => out
                    .kept
                    .push((r.clone(), "an SPF naming no old provider".into())),
            },
            "TXT" if lower.starts_with("protonmail-verification=") => out
                .stale
                .push((r.clone(), "Proton's domain verification".into())),
            "TXT" if name == format!("_dmarc.{zone}") => match provider_of(&lower) {
                Some(p) => out
                    .stale
                    .push((r.clone(), format!("DMARC reporting to {p}"))),
                None => out
                    .kept
                    .push((r.clone(), "a DMARC policy naming no old provider".into())),
            },
            "TXT" | "CNAME" if dkim && matches!(selector, "fm1" | "fm2" | "fm3") => {
                out.stale.push((r.clone(), "Fastmail's DKIM key".into()))
            }
            "TXT" | "CNAME" if dkim && selector.starts_with("protonmail") => {
                out.stale.push((r.clone(), "Proton's DKIM key".into()))
            }
            "TXT" | "CNAME" if dkim && provider_of(&lower).is_some() => out.stale.push((
                r.clone(),
                format!(
                    "{}'s DKIM key",
                    provider_of(&lower).unwrap_or("an old provider")
                ),
            )),
            _ => {}
        }
    }
    out
}

/// Restrict a subdomain's review to its exact mail names, never its siblings, descendants or apex.
pub fn subdomain_dns_review(domain: &str, records: &[DnsRecord]) -> DnsReview {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let suffix = format!("._domainkey.{domain}");
    let dmarc = format!("_dmarc.{domain}");
    let records: Vec<_> = records
        .iter()
        .filter(|record| {
            let name = record.name.trim_end_matches('.').to_ascii_lowercase();
            let exact = name == domain;
            let selector = name
                .strip_suffix(&suffix)
                .is_some_and(|label| !label.is_empty() && !label.contains('.'));
            exact || (!record.kind.eq_ignore_ascii_case("MX") && (name == dmarc || selector))
        })
        .cloned()
        .collect();
    review_dns(&domain, &records, true)
}

/// What turning Email Routing on does to the zone, one line per record Cloudflare names
/// (`wanted`): added, or already there; beside any record of the same type and name the zone
/// has (`have`), which stays. Empty when Cloudflare named none.
pub fn routing_adds(wanted: &[DnsRecord], have: &[DnsRecord]) -> Vec<String> {
    let same = |a: &str, b: &str| {
        a.trim().trim_matches('"').trim_end_matches('.')
            == b.trim().trim_matches('"').trim_end_matches('.')
    };
    wanted
        .iter()
        .map(|w| {
            let kind = w.kind.to_ascii_uppercase();
            let beside: Vec<&DnsRecord> = have
                .iter()
                .filter(|h| {
                    h.kind.eq_ignore_ascii_case(&kind) && h.name.eq_ignore_ascii_case(&w.name)
                })
                .collect();
            let content = w.content.trim().trim_matches('"');
            if beside.iter().any(|h| same(&h.content, &w.content)) {
                format!("{kind} {} \"{content}\": already there", w.name)
            } else if beside.is_empty() {
                format!("add {kind} {} \"{content}\"", w.name)
            } else {
                let kept: Vec<String> = beside
                    .iter()
                    .map(|h| format!("\"{}\"", h.content.trim().trim_matches('"')))
                    .collect();
                format!(
                    "add {kind} {} \"{content}\", beside {} (kept)",
                    w.name,
                    kept.join(", ")
                )
            }
        })
        .collect()
}

/// The digest of what is uploaded as the data Worker: its build and every binding but the
/// secret's value.
pub fn data_worker_digest(
    artifact: &str,
    name: &str,
    backup: Option<&str>,
    mail_import: bool,
    mail_import_audit: Option<&str>,
) -> String {
    let mut spec = json!({
        "artifact": artifact,
        "name": name,
        "bindings": ["DATA", "DB", "INSTANCE", "DATA_KEY", "BACKUP", "B2_KEYS"],
        "backup": backup,
        "compatibility_date": super::plan::COMPATIBILITY_DATE,
    });
    if mail_import {
        spec["mail_import"] = json!(true);
    }
    if let Some(bucket) = mail_import_audit {
        spec["mail_import_audit"] = json!(bucket);
    }
    pigeon_core::oauth::hash(&spec.to_string())
}

/// Plan only literal recipients on a subdomain. The governing zone's routing and catch-all are
/// deliberately not consulted. Cloudflare documents subdomain setup in the dashboard, not a
/// subdomain-specific API contract for enabling it.
fn subdomain_mail_steps(
    config: &EmailConfig,
    zone: &str,
    worker: &str,
    seen: &SeenData,
    ledger: &Ledger,
    steps: &mut Vec<Step>,
) {
    let domain = &config.domain;
    if config.recipient_mailboxes || config.scope == datastore::ForwardScope::All {
        steps.push(Step::Blocked {
            why: format!(
                "Mail on {domain} supports only listed addresses, never a zone catch-all."
            ),
        });
        return;
    }
    let Some(zone_id) = seen.zone_id.as_ref().filter(|id| !id.is_empty()) else {
        steps.push(Step::Blocked {
            why: format!("the governing zone {zone} for {domain} is not in the instance's account"),
        });
        return;
    };
    if !seen
        .zone
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(zone))
    {
        steps.push(Step::Blocked {
            why: format!("mail for {domain} was not observed in its governing zone {zone}"),
        });
        return;
    }
    let review = subdomain_dns_review(domain, &seen.dns);
    if !review.foreign_mx.is_empty() {
        let mx: Vec<_> = review
            .foreign_mx
            .iter()
            .map(|r| r.content.as_str())
            .collect();
        steps.push(Step::Blocked {
            why: format!(
                "{domain} has MX records that are not Cloudflare's ({}); review them in {zone} \
                 and remove them by hand only if you intend to switch mail providers",
                mx.join(", ")
            ),
        });
        return;
    }
    for (r, why) in review.stale.iter().chain(&review.kept) {
        steps.push(Step::Ok {
            what: format!("{} record", r.kind),
            name: format!("{} ({why}, kept)", r.name),
        });
    }
    if !seen.subdomain_routing_enabled {
        steps.push(Step::Blocked {
            why: format!(
                "In the Cloudflare dashboard for {zone}, go to Email Routing → Settings → \
                 Subdomains and add {domain}. Wait for DNS to propagate, then plan again: \
                 pigeon waits for Cloudflare's three MX and SPF on {domain} and its \
                 cfYYYY-N._domainkey DKIM key on {domain} or {zone}. \
                 Do not change the apex catch-all."
            ),
        });
        return;
    }
    steps.push(Step::Ok {
        what: "subdomain Email Routing".into(),
        name: domain.clone(),
    });
    let Some(rules) = &seen.email_rules else {
        steps.push(Step::Blocked {
            why: format!(
                "could not verify the complete list of literal rules for {domain} in {zone}"
            ),
        });
        return;
    };
    let mut addresses: Vec<_> = config.addresses.iter().map(|a| &a.local).collect();
    addresses.sort_unstable();
    addresses.dedup();
    for local in addresses {
        let address = format!("{local}@{domain}");
        let mut matches = rules
            .iter()
            .filter(|r| r.address.eq_ignore_ascii_case(&address));
        steps.push(match (matches.next(), matches.next()) {
            (None, _) => Step::CreateEmailRule {
                zone: zone.into(),
                zone_id: zone_id.clone(),
                domain: domain.clone(),
                address,
                worker: worker.into(),
            },
            (Some(rule), None)
                if rule.enabled
                    && rule.worker.as_deref() == Some(worker)
                    && !rule.id.is_empty()
                    && ledger.email_rules.iter().any(|(z, id)| z == zone_id && id == &rule.id) =>
            {
                Step::Ok { what: "literal email rule".into(), name: address }
            }
            _ => Step::Conflict {
                what: "literal email rule".into(),
                name: address,
                why: "an existing literal rule is unowned, duplicated, or not configured as expected; \
                      pigeon will not overwrite or delete it".into(),
            },
        });
    }
    destination_steps(config, seen, steps);
}

pub(crate) fn owned_apex_conflict(zone: &str, seen: &SeenData) -> Option<String> {
    let review = subdomain_dns_review(zone, &seen.dns);
    if !review.foreign_mx.is_empty() {
        return Some(format!(
            "{zone} has non-Cloudflare apex MX records. Review the mail cutover in Cloudflare first."
        ));
    }
    let rules = seen.email_rules.as_ref()?;
    if rules.iter().any(|rule| {
        rule.enabled
            && rule
                .address
                .rsplit_once('@')
                .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case(zone))
    }) {
        return Some(format!(
            "{zone} has an enabled literal apex rule that could intercept the catch-all. Review it in Cloudflare."
        ));
    }
    if !super::data_apply::owned_apex_spf_usable(zone, &seen.dns, seen.routing_enabled) {
        return Some(format!(
            "{zone} needs a single Cloudflare-compatible apex SPF policy. Verify it in Cloudflare."
        ));
    }
    if seen.routing_enabled && !super::data_apply::subdomain_mail_dns(zone, zone, &seen.dns) {
        return Some(format!(
            "{zone} is missing Cloudflare's apex MX, SPF or DKIM. Verify Email Routing DNS in Cloudflare."
        ));
    }
    None
}

/// What to do about the email domain's mail records and routing.
fn mail_steps(
    config: &EmailConfig,
    worker: &str,
    seen: &SeenData,
    ledger: &Ledger,
    steps: &mut Vec<Step>,
) {
    let zone = config.domain.clone();
    let Some(zone_id) = seen.zone_id.clone() else {
        steps.push(Step::Blocked {
            why: format!("the zone {zone} is not in the instance's account"),
        });
        return;
    };
    if seen.owned_apex_mail {
        if seen.email_rules.is_none() {
            steps.push(Step::Blocked {
                why: format!("could not verify the complete Email Routing rule list for {zone}"),
            });
            return;
        }
        if let Some(why) = owned_apex_conflict(&zone, seen) {
            steps.push(Step::Blocked { why });
            return;
        }
    }
    let review = if seen.owned_apex_mail {
        subdomain_dns_review(&zone, &seen.dns)
    } else {
        dns_review(&zone, &seen.dns)
    };
    if !review.foreign_mx.is_empty() {
        let mx: Vec<String> = review
            .foreign_mx
            .iter()
            .map(|r| r.content.clone())
            .collect();
        steps.push(Step::Blocked {
            why: format!(
                "{zone} has a live MX that is not Cloudflare's ({}): another provider still \
                 receives its mail; delete it by hand first, if that is what you want",
                mx.join(", ")
            ),
        });
        return;
    }
    for (r, why) in &review.stale {
        if seen.owned_apex_mail {
            steps.push(Step::Ok {
                what: format!("{} record", r.kind),
                name: format!("{} ({why}, kept)", r.name),
            });
            continue;
        }
        steps.push(Step::RemoveStaleDns {
            zone_id: zone_id.clone(),
            id: r.id.clone(),
            name: r.name.clone(),
            kind: r.kind.clone(),
            content: r.content.clone(),
            why: why.clone(),
        });
    }
    for (r, why) in &review.kept {
        steps.push(Step::Ok {
            what: format!("{} record", r.kind),
            name: format!("{} ({why}, kept)", r.name),
        });
    }
    steps.push(if seen.routing_enabled {
        Step::Ok {
            what: "Email Routing".into(),
            name: zone.clone(),
        }
    } else {
        Step::EnableEmailRouting {
            zone: zone.clone(),
            zone_id: zone_id.clone(),
            adds: routing_adds(&seen.routing_dns, &seen.dns),
        }
    });
    steps.push(match (&seen.catch_all, seen.catch_all_other) {
        (Some(w), _)
            if w == worker
                && (!seen.owned_apex_mail || ledger.tenant_catch_alls.contains(&zone_id)) =>
        {
            Step::Ok {
                what: "catch-all".into(),
                name: zone.clone(),
            }
        }
        (Some(w), _) if seen.owned_apex_mail || !ledger.email_zones.contains(&zone) => {
            Step::Conflict {
                what: "catch-all".into(),
                name: zone.clone(),
                why: format!("it sends to Worker {w}, which pigeon did not set"),
            }
        }
        (None, true) if seen.owned_apex_mail || !ledger.email_zones.contains(&zone) => {
            Step::Conflict {
                what: "catch-all".into(),
                name: zone.clone(),
                why: "it is enabled with another action, which pigeon did not set".into(),
            }
        }
        _ => Step::SetCatchAll {
            zone: zone.clone(),
            zone_id,
            worker: worker.to_string(),
        },
    });
    destination_steps(config, seen, steps);
}

fn destination_steps(config: &EmailConfig, seen: &SeenData, steps: &mut Vec<Step>) {
    for d in config.destinations() {
        match seen.destinations.iter().find(|s| s.email == d) {
            Some(s) if s.verified => steps.push(Step::Ok {
                what: "forward destination".into(),
                name: d,
            }),
            Some(_) => steps.push(Step::Pending {
                what: format!("forward destination {d}"),
                why: "not verified yet: open the link Cloudflare emailed to it; mail meant for \
                      it is stored and the failed forward recorded until then"
                    .into(),
            }),
            None => {
                steps.push(Step::AddDestination { email: d.clone() });
                steps.push(Step::Pending {
                    what: format!("forward destination {d}"),
                    why: "Cloudflare emails it a link once added; forwarding waits until it is \
                          verified"
                        .into(),
                });
            }
        }
    }
}

/// The Data stores pigeon created for an instance, by name, as its ledger has them: the D1
/// databases a data plan made, except their catalogs (`{store}-catalog`). A plan never
/// deletes them, so a store once created stays here under the name it was created with.
pub fn created_stores(ledger: &Ledger) -> Vec<&str> {
    ledger
        .databases
        .iter()
        .filter(|db| {
            !ledger
                .databases
                .iter()
                .any(|store| datastore::catalog_name(store) == **db)
        })
        .map(String::as_str)
        .collect()
}

/// The data store's and email's steps for `instance`. Empty when its record does not enable
/// the store. `owned` is what is platform-owned on home: the store's Worker may never be one.
pub fn data_steps(
    instance: &Instance,
    seen: &SeenData,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
) -> Vec<Step> {
    data_steps_with(instance, seen, ledger, owned, false)
}

/// [`data_steps`], with `backup_rescan` as `instance_plan`'s `data_backup_rescan` asks.
pub fn data_steps_with(
    instance: &Instance,
    seen: &SeenData,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    backup_rescan: bool,
) -> Vec<Step> {
    let mut parts = data_parts_with(instance, seen, ledger, owned, backup_rescan);
    parts.store.append(&mut parts.rest);
    parts.store
}

/// Why `instance_plan {data_backup_rescan: true}` cannot rescan the backup: no backup in the
/// record, no B2 key, or a backup queue read by something other than the store's Worker.
/// `None` when it can.
pub fn rescan_refusal(instance: &Instance, seen: &SeenData) -> Option<String> {
    let Some(backup) = crate::data_store::backup(instance) else {
        return Some(
            "a backup rescan needs a B2 backup, and the record names none (data.backup)".into(),
        );
    };
    if !seen.backup_key {
        return Some(format!(
            "a backup rescan needs the B2 key for {}: set {} first, then plan the rescan",
            backup.bucket,
            crate::data_store::b2_slot(instance)
        ));
    }
    let name = crate::data_store::store_name(instance);
    let worker = crate::data_store::worker(instance).unwrap_or_else(|| name.clone());
    let queue = datastore::backup_queue(&name);
    match seen.backup_consumers.as_slice() {
        [consumer] if consumer.is_worker(&worker) => None,
        [] => Some(format!(
            "a backup rescan needs {worker} consuming backup queue {queue}: plan once \
             without the rescan to configure it"
        )),
        consumers => Some(format!(
            "a backup rescan needs {worker} alone on backup queue {queue}, which is {}",
            consumer_conflict(&queue, &worker, consumers)
        )),
    }
}

/// The data plan in the order a linked instance's plan places it (docs/plans/linked-data.md,
/// decision 7): `store` (bucket, D1, migrations and, in a Worker of its own, its upload) before
/// the instance Worker's steps, `rest` (backup, email configuration, mail) after them, and the
/// store `inline` in the instance Worker when the record places it there and there is a build.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DataParts {
    pub store: Vec<Step>,
    pub rest: Vec<Step>,
    pub inline: Option<InlineData>,
}

/// [`data_steps`] in its [`DataParts`].
pub fn data_parts(
    instance: &Instance,
    seen: &SeenData,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
) -> DataParts {
    data_parts_with(instance, seen, ledger, owned, false)
}

/// [`data_parts`], and with `backup_rescan` a new inventory generation
/// ([`backup_generation_at`] the ledger's rescans plus one): the store's Worker is uploaded
/// again binding it, and its kickoff is queued after that upload, among the backup steps. A
/// refusal ([`rescan_refusal`]) stops the plan with its reason.
pub fn data_parts_with(
    instance: &Instance,
    seen: &SeenData,
    ledger: &Ledger,
    owned: Option<&PlatformOwned>,
    backup_rescan: bool,
) -> DataParts {
    let mut parts = DataParts::default();
    if backup_rescan && let Some(why) = rescan_refusal(instance, seen) {
        parts.rest.push(Step::Blocked { why });
        return parts;
    }
    let Some(settings) = crate::data_store::settings(instance) else {
        return parts;
    };
    let name = crate::data_store::store_name(instance);
    let blocked = |why: String| DataParts {
        store: vec![Step::Blocked { why }],
        ..Default::default()
    };
    if let Some(t) = settings
        .tier
        .as_deref()
        .filter(|t| *t != datastore::TIER_LITE)
    {
        return blocked(format!("the data store's tier {t} is not built yet"));
    }
    if owned.is_some_and(|o| o.worker(&name)) {
        return blocked(format!("{name} is {}", super::plan::PLATFORM_OWNED));
    }
    // Never a second store beside the one pigeon created under another name: the record check
    // refuses the rename, and this holds if the store was created after the record was checked.
    if let Some(why) = super::record::store_rename(instance, ledger) {
        return blocked(why);
    }
    let inline = crate::data_store::inline(instance);
    let expected = super::data_mint::expected(instance, ledger);
    let publisher = seen
        .publisher
        .as_ref()
        .filter(|p| p.applies_to(instance, &name, expected));
    let mints = super::data_mint::mints(instance);
    if super::data_mint::wanted(instance) && (inline || (!mints && publisher.is_none())) {
        return blocked(
            "multipart publishing requires a standalone linked Data Worker, its existing private bucket, and its own publisher credential".into(),
        );
    }

    let Some(worker) = crate::data_store::worker(instance) else {
        return blocked(
            "the data store runs inline in the instance's own Worker, and the record names none"
                .into(),
        );
    };
    let mut steps = Vec::new();
    // Dehydrating (docs/plans/data-dehydrate.md): a `verified` store's plan deletes the bucket,
    // and a dehydrated one's bucket stays gone.
    let dehydration = dehydration(instance, seen, ledger);
    let dehydrated = crate::data_store::dehydrate(instance)
        .is_some_and(|d| d.state == pigeon_ingest::dehydrate::State::Dehydrated);
    let deleting = matches!(dehydration, Dehydration::Delete(_));
    let gone = !seen.bucket_exists && (dehydrated || deleting);
    let settled = dehydrated || deleting || matches!(dehydration, Dehydration::Stop(_));
    if let Dehydration::Stop(why) = &dehydration {
        steps.push(Step::Blocked { why: why.clone() });
    }
    let bucket_ours = ledger.buckets.contains(&name);
    steps.push(match (seen.bucket_exists, bucket_ours) {
        (false, _) if gone => Step::Keep {
            what: "R2 bucket".into(),
            name: name.clone(),
            why: "deleted by dehydration: its objects are in the B2 backup (restore from B2)"
                .into(),
        },
        (false, _) => Step::CreateBucket {
            name: name.clone(),
            jurisdiction: None,
            protected: false,
        },
        (true, true) => Step::Ok {
            what: "bucket".into(),
            name: name.clone(),
        },
        (true, false) => Step::Conflict {
            what: "bucket".into(),
            name: name.clone(),
            why: "a bucket with this name exists, and pigeon did not create it".into(),
        },
    });
    let db_ours = ledger.databases.contains(&name);
    match (&seen.database, db_ours) {
        (None, _) => steps.push(Step::CreateDatabase { name: name.clone() }),
        (Some(_), true) => steps.push(Step::Ok {
            what: "D1 database".into(),
            name: name.clone(),
        }),
        (Some(_), false) => steps.push(Step::Conflict {
            what: "D1 database".into(),
            name: name.clone(),
            why: "a D1 database with this name exists, and pigeon did not create it".into(),
        }),
    }
    if let Some(why) = datastore::migration_refusal(&seen.tables) {
        steps.push(Step::Blocked { why });
    }
    // Legacy 0010 already created all authoritative archive deletion tables. Avoid
    // allocating even a migration marker in an existing full primary database.
    let home = instance.account == super::record::AccountRef::Home;
    let needs_archive_state = !inline
        && !seen
            .applied
            .iter()
            .any(|id| id == pigeon_ingest::archive_delete::MIGRATION);
    steps.push(if home && !inline {
        migration_step(&name, &seen.applied, datastore::MIGRATIONS.iter())
    } else {
        migration_step(
            &name,
            &seen.applied,
            datastore::main_migrations(needs_archive_state),
        )
    });
    let catalog = (!inline && !home).then(|| datastore::catalog_name(&name));
    if let Some(catalog) = &catalog {
        steps.push(
            match (seen.catalog.is_some(), ledger.databases.contains(catalog)) {
                (false, _) => Step::CreateDatabase {
                    name: catalog.clone(),
                },
                (true, true) => Step::Ok {
                    what: "D1 catalog database".into(),
                    name: catalog.clone(),
                },
                (true, false) => Step::Conflict {
                    what: "D1 catalog database".into(),
                    name: catalog.clone(),
                    why: "a D1 database with this name exists, and pigeon did not create it".into(),
                },
            },
        );
        steps.push(migration_step(
            catalog,
            &seen.catalog_applied,
            datastore::CATALOG_MIGRATIONS.iter(),
        ));
    }
    steps.extend(capacity(&name, catalog.as_deref(), seen));
    let backup = settings.backup.as_ref().map(|b| b.bucket.clone());
    // The rescan the Worker binds: the ledger's, or the next one when a rescan is asked for.
    let rescan = ledger.backup_rescans + u32::from(backup_rescan);
    let backup_config = queue_generation_at(instance, rescan);
    let backup_rescan_bound = (backup.is_some() && rescan > 0).then_some(rescan);
    // The export runs on the backup queue (docs/plans/data-export.md), so an export without a
    // backup has the queue too.
    let queued = backup.is_some() || crate::data_store::export(instance).is_some();
    if queued {
        for q in [datastore::backup_dlq(&name), datastore::backup_queue(&name)] {
            steps.push(
                match (seen.queues.contains(&q), ledger.queues.contains(&q)) {
                    (false, _) => Step::CreateQueue {
                        name: q,
                        consumer: None,
                        dead_letter: None,
                    },
                    (true, true) => Step::Ok {
                        what: "queue".into(),
                        name: q,
                    },
                    (true, false) => Step::Conflict {
                        what: "queue".into(),
                        name: q,
                        why: "a queue with this name exists, and pigeon did not create it".into(),
                    },
                },
            );
        }
    }
    let mail_import = crate::data_store::mail_import_enabled(instance);
    let mail_import_audit =
        crate::data_store::mail_import_audit_bucket(instance).map(str::to_string);
    let ingest_runtime = super::data_ingest_runtime::configured(instance);
    if ingest_runtime.is_some() && inline {
        return blocked("Backblaze ingest containers require a standalone Data Worker.".into());
    }
    match &seen.artifact {
        None => steps.push(Step::Blocked {
            why: format!(
                "there is no build of the data Worker yet: build src/data-worker and put it in \
                 {ARTIFACTS} (docs/plans/email.md, follow-up 2)"
            ),
        }),
        Some(artifact) if inline => {
            parts.inline = Some(InlineData {
                artifact: artifact.clone(),
                bucket: name.clone(),
                database: name.clone(),
                backup: backup.clone(),
                backup_config: backup_config.clone(),
                mail_import,
                mail_import_audit: mail_import_audit.clone(),
                reach: reach_moved(seen, &worker),
            });
        }
        Some(artifact) => {
            let owned_sources = match crate::ingest::connections::owned_bindings(instance) {
                Ok(sources) => sources,
                Err(error) => {
                    steps.push(Step::Blocked {
                        why: error.to_string(),
                    });
                    parts.store = steps;
                    return parts;
                }
            };
            let missing: Vec<_> = owned_sources
                .iter()
                .filter(|source| !seen.source_slots.contains(&source.slot))
                .collect();
            if !missing.is_empty() {
                for source in missing {
                    steps.push(Step::Blocked {
                        why: format!(
                            "Set {} for {} in the owning account's Cloudflare Secrets Store.",
                            source.slot, source.reference.name
                        ),
                    });
                }
                parts.store = steps;
                return parts;
            }
            let module = data_worker_digest(
                artifact,
                &name,
                backup_config.as_deref(),
                mail_import,
                mail_import_audit.as_deref(),
            );
            let module = if let Some(catalog) = &catalog {
                pigeon_core::oauth::hash(
                    &json!({ "data_worker": module, "catalog": catalog }).to_string(),
                )
            } else {
                module
            };
            let module = if let Some(publisher) = publisher {
                pigeon_core::oauth::hash(
                    &json!({ "data_worker": module, "multipart_publisher": publisher }).to_string(),
                )
            } else {
                module
            };
            let module = if owned_sources.is_empty() {
                module
            } else {
                pigeon_core::oauth::hash(
                    &json!({
                        "data_worker": module, "owned_ingest_sources": owned_sources,
                    })
                    .to_string(),
                )
            };
            let module = match ingest_runtime {
                Some(runtime) => pigeon_core::oauth::hash(
                    &json!({
                        "data_worker": module, "ingest_runtime": runtime,
                    })
                    .to_string(),
                ),
                None => module,
            };
            let module = match &seen.scaleway_compute {
                Some(compute) => pigeon_core::oauth::hash(
                    &json!({
                        "data_worker": module, "scaleway_compute": compute,
                    })
                    .to_string(),
                ),
                None => module,
            };
            let module = match &seen.digitalocean_compute {
                Some(compute) => pigeon_core::oauth::hash(
                    &json!({
                        "data_worker": module, "digitalocean_compute": compute,
                    })
                    .to_string(),
                ),
                None => module,
            };
            // Dehydrating binds the Worker anew: frozen, then with no bucket
            // (docs/plans/data-dehydrate.md). A store not being dehydrated keeps its digest.
            let dehydrate = crate::data_store::dehydrate_binding(instance);
            let bound = |binding: Option<pigeon_ingest::dehydrate::Binding>| match binding {
                Some(binding) => pigeon_core::oauth::hash(
                    &json!({ "data_worker": module, "dehydrate": binding.as_str() }).to_string(),
                ),
                None => module.clone(),
            };
            // The approved export binds the Worker anew (docs/plans/data-export.md); without
            // one the digest is as before.
            let export = crate::data_store::export_binding(instance);
            let exported = |module: String| match &export {
                Some(e) => pigeon_core::oauth::hash(
                    &json!({ "data_worker": module, "export": e }).to_string(),
                ),
                None => module,
            };
            let dehydrated_module =
                exported(bound(Some(pigeon_ingest::dehydrate::Binding::Dehydrated)));
            let module = exported(bound(dehydrate));
            let uploaded = ledger
                .workers
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, d)| d.as_str());
            let reach = reach_moved(seen, &name);
            let upload = |replaces, reason| Step::UploadDataWorker {
                name: name.clone(),
                artifact: artifact.clone(),
                bucket: name.clone(),
                database: name.clone(),
                catalog: catalog.clone(),
                backup: backup.clone(),
                mail_import,
                mail_import_audit: mail_import_audit.clone(),
                ingest_runtime: ingest_runtime.cloned(),
                publisher: publisher.cloned(),
                scaleway_compute: seen.scaleway_compute.clone(),
                digitalocean_compute: seen.digitalocean_compute.clone().map(Box::new),
                backup_rescan: backup_rescan_bound,
                dehydrate,
                export: export.clone().map(Box::new),
                module: module.clone(),
                replaces,
                reason,
            };
            if publisher.is_some() && !gone {
                steps.push(if seen.multipart_lifecycle {
                    Step::Ok {
                        what: "multipart lifecycle rule".into(),
                        name: name.clone(),
                    }
                } else {
                    Step::SetMultipartLifecycle {
                        bucket: name.clone(),
                    }
                });
            }
            steps.push(match (seen.worker_exists, uploaded) {
                (false, _) => upload(false, None),
                (true, Some(d))
                    if d == module
                        && (catalog.is_none()
                            || (seen.catalog.is_some() && seen.catalog == seen.bound_catalog))
                        && (ingest_runtime.is_none() || seen.ingest_container)
                        && reach.is_none() =>
                {
                    Step::Ok {
                        what: "data Worker".into(),
                        name: name.clone(),
                    }
                }
                (true, Some(_)) => upload(true, reach),
                (true, None) => Step::Conflict {
                    what: "worker".into(),
                    name: name.clone(),
                    why: "a Worker with this name exists, and pigeon did not upload it".into(),
                },
            });
            // The deletion, then the Worker again with no bucket bound.
            if let Dehydration::Delete(deletion) = &dehydration {
                steps.extend(deletion.iter().cloned());
                let mut last = upload(true, None);
                if let Step::UploadDataWorker {
                    dehydrate, module, ..
                } = &mut last
                {
                    *dehydrate = Some(pigeon_ingest::dehydrate::Binding::Dehydrated);
                    *module = dehydrated_module.clone();
                }
                steps.push(last);
            }
            // After the upload binds the current credential: the earlier ones go. A failed
            // upload stops the apply before these run.
            if let Some(p) = publisher {
                for (id, slot) in &seen.stale_publisher_slots {
                    steps.push(Step::RemovePublisherSlot {
                        store: p.store.clone(),
                        id: id.clone(),
                        slot: slot.clone(),
                    });
                }
                for token in &ledger.multipart_retired {
                    steps.push(Step::RevokePublisherToken {
                        token: token.clone(),
                        bucket: name.clone(),
                    });
                }
            }
            // Minting comes last, so the upload above still binds what was approved; the next
            // plan binds the new token.
            if mints && seen.mint_due && !gone {
                steps.push(match &seen.mint_store {
                    Some(store) => Step::MintPublisherToken {
                        bucket: name.clone(),
                        store: store.clone(),
                    },
                    // A shared account tenant's plan creates the account's one store
                    // (docs/plans/shared-tenant-ingest.md); the next plan mints into it.
                    None if instance.shared_sites => Step::CreateSecretsStore {
                        name: crate::secrets::LINKED_STORE.into(),
                    },
                    None => Step::Blocked {
                        why: "Set up the linked instance's Secrets Store for the minted \
                              multipart publisher."
                            .into(),
                    },
                });
            }
        }
    }
    parts.store = steps;
    let mut steps = Vec::new();
    // The backup queue's consumer: the store's Worker, for the backup and the export alike.
    if queued {
        let queue = datastore::backup_queue(&name);
        steps.push(match seen.backup_consumers.as_slice() {
            [] => Step::ConfigureBackupConsumer {
                queue: queue.clone(),
                worker: worker.clone(),
                dead_letter: datastore::backup_dlq(&name),
            },
            [consumer] if consumer.is_worker(&worker) => Step::Ok {
                what: "backup consumer".into(),
                name: worker.clone(),
            },
            consumers => Step::Conflict {
                what: "backup queue".into(),
                name: queue.clone(),
                why: consumer_conflict(&queue, &worker, consumers),
            },
        });
    }
    // The B2 backup (ingest.md decision 10).
    match &settings.backup {
        None => steps.push(Step::Pending {
            what: "B2 backup".into(),
            why: "the record names no backup bucket (data.backup); nothing is \
                  copied offsite until it does"
                .into(),
        }),
        Some(b) => {
            let queue = datastore::backup_queue(&name);
            if !gone {
                steps.push(if seen.notification {
                    Step::Ok {
                        what: "bucket notification".into(),
                        name: format!("{name} → {queue}"),
                    }
                } else {
                    Step::AddBucketNotification {
                        bucket: name.clone(),
                        queue: queue.clone(),
                    }
                });
            }
            if let Some(generation) = backup_config
                && !settled
                && seen.backup_key
                && ledger.backup_inventory.as_deref() != Some(&generation)
            {
                steps.push(Step::QueueBackupInventory {
                    queue,
                    generation,
                    rescan: backup_rescan_bound,
                });
            }
            if !seen.backup_key {
                let slot = crate::data_store::b2_slot(instance);
                let expected = format!(
                    "`KEY_ID:APPLICATION_KEY`, scoped to backup bucket {}",
                    b.bucket
                );
                steps.push(if instance.account == super::record::AccountRef::Home {
                    Step::Pending {
                        what: format!("B2 key for {}", b.bucket),
                        why: format!("set {slot} on Access ({expected})"),
                    }
                } else {
                    Step::Blocked {
                        why: format!("set {slot} in the linked account's Cloudflare Secrets Store ({expected}): propose `{}` for this instance, and the person pastes the key on its card", crate::ingest::backup_key::SET_KEY),
                    }
                });
            }
        }
    }
    // The job audit is always on with ingest (docs/plans/console-timeline.md, T13): a linked
    // space's ingest keeps every run's audit in one private bucket of its account, which the
    // `instance-put` that sets `jobs.audit_bucket` creates or reuses; the plan names it, and
    // makes it again when it is gone.
    if let Some(bucket) = crate::jobs_audit::planned_bucket(instance) {
        steps.push(
            match (
                crate::jobs_audit::configured_bucket(instance),
                seen.jobs_audit_bucket,
            ) {
                (None, _) => Step::Pending {
                    what: format!("job audit bucket {bucket}"),
                    why: "ingest keeps every run's audit in it; turning Data on in Settings sets \
                          it up with the passkey"
                        .into(),
                },
                (Some(_), Some(false)) => Step::CreateBucket {
                    name: bucket,
                    jurisdiction: None,
                    protected: false,
                },
                (Some(_), _) => Step::Ok {
                    what: "job audit bucket".into(),
                    name: bucket,
                },
            },
        );
    }
    if let Some(config) = crate::email::config(instance) {
        if seen.config_digest.as_deref() != Some(config.digest().as_str()) {
            steps.push(Step::WriteEmailConfig {
                database: name.clone(),
                digest: config.digest(),
            });
        } else {
            steps.push(Step::Ok {
                what: "email configuration".into(),
                name: name.clone(),
            });
        }
        match mail_zone(&config.domain, &instance.zones) {
            Some(zone) if !zone.eq_ignore_ascii_case(&config.domain) && instance.shared_sites => {
                subdomain_mail_steps(&config, zone, &worker, seen, ledger, &mut steps);
            }
            Some(zone)
                if zone.eq_ignore_ascii_case(&config.domain)
                    && (!instance.shared_sites || seen.owned_apex_mail) =>
            {
                mail_steps(&config, &worker, seen, ledger, &mut steps);
            }
            _ => steps.push(Step::Blocked {
                why: format!(
                    "mail domain {} must be {} a listed zone",
                    config.domain,
                    if instance.shared_sites {
                        "an owned apex or a subdomain of"
                    } else {
                        "the apex of"
                    },
                ),
            }),
        }
    }
    parts.rest = steps;
    parts
}

fn migration_step(
    name: &str,
    applied: &[String],
    migrations: impl Iterator<Item = &'static datastore::Migration>,
) -> Step {
    let pending: Vec<String> = migrations
        .filter(|migration| !applied.iter().any(|id| id == migration.id))
        .map(|migration| migration.id.to_string())
        .collect();
    if pending.is_empty() {
        Step::Ok {
            what: "migrations".into(),
            name: name.to_string(),
        }
    } else {
        Step::Migrate {
            database: name.to_string(),
            migrations: pending,
        }
    }
}

fn capacity(name: &str, catalog: Option<&str>, seen: &SeenData) -> Vec<Step> {
    seen.database_bytes
        .map(|bytes| (name, bytes, seen.database_used_bytes))
        .into_iter()
        .chain(
            catalog
                .zip(seen.catalog_bytes)
                .map(|(name, bytes)| (name, bytes, seen.catalog_used_bytes)),
        )
        .map(|(name, bytes, used)| {
            let capacity = datastore::DatabaseCapacity::new(bytes, used);
            Step::DataCapacity {
                database: name.to_string(),
                bytes,
                used_bytes: capacity.used_bytes,
                warn: capacity.warn(),
            }
        })
        .collect()
}

pub const CATALOG_CLEANUP_RUNNING: &str =
    "Legacy catalog cleanup is already running. Check data_database_stats for progress.";

/// Operations that must wait for the cleanup job before touching a shared database or Worker.
pub(super) fn excludes_catalog_cleanup(step: &Step) -> bool {
    matches!(
        step,
        Step::CreateDatabase { .. }
            | Step::Migrate { .. }
            | Step::DropLegacyCatalog { .. }
            | Step::UploadDataWorker { .. }
            | Step::UploadWorker { data: Some(_), .. }
            | Step::StartBrowseBackfill
    )
}

/// The separate, explicitly requested post-cutover cleanup plan.
pub fn catalog_cleanup(instance: &Instance, seen: &SeenData, ledger: &Ledger) -> Vec<Step> {
    let name = crate::data_store::store_name(instance);
    let catalog = datastore::catalog_name(&name);
    let mut steps = capacity(&name, Some(&catalog), seen);
    if seen.catalog_cleanup_active {
        steps.push(Step::Blocked {
            why: CATALOG_CLEANUP_RUNNING.into(),
        });
        return steps;
    }
    let blocked = || Step::Blocked {
        why: "Complete and verify the standalone Data catalog cutover before requesting cleanup."
            .into(),
    };
    let (Some(database_id), Some(catalog_id)) = (&seen.database, &seen.catalog) else {
        steps.push(blocked());
        return steps;
    };
    if crate::data_store::inline(instance)
        || !ledger.databases.contains(&name)
        || !ledger.databases.contains(&catalog)
        || !ledger.workers.iter().any(|(worker, _)| worker == &name)
        || seen.bound_catalog.as_ref() != Some(catalog_id)
        || !seen.tables.iter().any(|table| table == "archive_deletions")
        || !seen.applied.iter().any(|id| {
            matches!(
                id.as_str(),
                pigeon_ingest::archive_delete::STATE_MIGRATION
                    | pigeon_ingest::archive_delete::MIGRATION
            )
        })
        || datastore::CATALOG_MIGRATIONS
            .iter()
            .any(|migration| !seen.catalog_applied.iter().any(|id| id == migration.id))
    {
        steps.push(blocked());
        return steps;
    }
    if seen.archive_deletion_active {
        steps.push(Step::Blocked {
            why: "Finish the active archive deletion before Data D1 maintenance.".into(),
        });
        return steps;
    }
    let tables: Vec<_> = datastore::LEGACY_CATALOG_TABLES
        .iter()
        .filter(|name| seen.tables.iter().any(|table| table == **name))
        .map(|name| name.to_string())
        .collect();
    if !tables.is_empty() && !seen.catalog_cleanup_supported {
        steps.push(Step::Blocked {
            why: "Update the standalone Data Worker through a regular instance plan before requesting catalog cleanup."
                .into(),
        });
        return steps;
    }
    steps.push(if tables.is_empty() && !seen.archive_maintenance_held {
        Step::Ok {
            what: "legacy catalog cleanup".into(),
            name,
        }
    } else {
        Step::DropLegacyCatalog {
            database: name,
            database_id: database_id.clone(),
            catalog_id: catalog_id.clone(),
            tables,
        }
    });
    steps
}

/// Add measurements to the owner's preview without including changing stats in its digest.
pub fn catalog_cleanup_measurements(
    tables: &[String],
    stats: &serde_json::Value,
) -> Vec<serde_json::Value> {
    let main = stats["main"]["tables"].as_array().into_iter().flatten();
    tables
        .iter()
        .map(|table| {
            let entry = main
                .clone()
                .find(|entry| entry["table"].as_str() == Some(table))
                .unwrap_or(&serde_json::Value::Null);
            let exact = entry["row_count_exact"].as_bool() == Some(true);
            let rows = match entry["row_count"].as_u64() {
                Some(count) if exact => format!("{count} rows"),
                Some(count) => format!("at least {count} rows"),
                None => "row count unavailable".to_string(),
            };
            let bytes = match (
                entry["table_bytes"].as_u64(),
                entry["index_bytes"].as_u64(),
                entry["estimated_payload_bytes"].as_u64(),
            ) {
                (Some(table), Some(indexes), _) => {
                    format!("{} table and index bytes", table.saturating_add(indexes))
                }
                (_, _, Some(bytes)) if exact => format!("{bytes} estimated payload bytes"),
                (_, _, Some(bytes)) => {
                    format!("{bytes} estimated payload bytes at the row-count floor")
                }
                _ => "byte estimate unavailable".to_string(),
            };
            serde_json::json!(format!("{table} ({rows}, {bytes})"))
        })
        .collect()
}

/// Where the data Worker's builds are kept, in the platform's own account: one folder per
/// digest, and `data-worker/current.json` naming the newest.
pub const ARTIFACTS: &str = "pigeon-data-artifacts/data-worker/";

/// Why the data steps (`data_steps`'s, apart from the site's) may not be applied: a step that stops the plan, or
/// an upload of anything but the store's own Worker. `None` when they may.
pub fn data_refusal(
    instance: &Instance,
    steps: &[Step],
    owned: Option<&PlatformOwned>,
) -> Option<String> {
    if let Some(Step::Blocked { why } | Step::Conflict { why, .. }) =
        steps.iter().find(|s| s.stops())
    {
        return Some(format!("something is in the way: {why}"));
    }
    let name = crate::data_store::store_name(instance);
    for s in steps {
        if let Step::UploadDataWorker { name: n, .. } = s
            && (*n != name || owned.is_some_and(|o| o.worker(n)))
        {
            return Some(format!(
                "the plan would upload {n}, which is not the data store's own Worker"
            ));
        }
    }
    None
}

/// One module of the data Worker's build, as `current.json` lists it.
#[derive(serde::Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Module {
    /// Its name in the upload, such as `shim.mjs` or `index.wasm`.
    pub name: String,
    /// `application/javascript+module` or `application/wasm`.
    pub content_type: String,
}

/// A build of the data Worker: `data-worker/{digest}/{module}` in [`ARTIFACTS`]' bucket, and
/// `data-worker/current.json` naming the newest.
#[derive(serde::Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    /// The SHA-256 of the modules' SHA-256s, in order (`artifact_digest`).
    pub digest: String,
    /// The module the runtime starts, one of `modules`.
    pub main: String,
    pub modules: Vec<Module>,
}

/// The bucket of [`ARTIFACTS`].
pub const ARTIFACT_BUCKET: &str = "pigeon-data-artifacts";

/// The key of a build's module.
pub fn module_key(digest: &str, name: &str) -> String {
    format!("data-worker/{digest}/{name}")
}

/// A build's digest from its modules' bytes, in order: checked against `current.json` before
/// anything is uploaded, so the person approves exactly what runs.
pub fn artifact_digest(modules: &[(&str, &[u8])]) -> String {
    let lines: Vec<String> = modules
        .iter()
        .map(|(name, bytes)| format!("{name} {}", datastore::sha256_hex(bytes)))
        .collect();
    datastore::sha256_hex(lines.join("\n").as_bytes())
}

/// What the data Worker's upload binds, by the names `src/data-worker` reads.
pub struct WorkerBindings<'a> {
    pub instance: &'a str,
    pub bucket: &'a str,
    pub database_id: &'a str,
    pub catalog_id: Option<&'a str>,
    pub data_key: &'a str,
    pub mail_import: bool,
    /// The backup bucket, its endpoint and region, with the Secrets Store holding its key.
    pub backup: Option<(&'a crate::data_store::Backup, &'a str, &'a str)>,
}

/// The upload's metadata: the main module, the compatibility date and the bindings.
pub fn worker_metadata(main: &str, b: &WorkerBindings<'_>) -> serde_json::Value {
    let mut bindings = vec![
        json!({ "type": "r2_bucket", "name": "DATA", "bucket_name": b.bucket }),
        json!({ "type": "d1", "name": "DB", "id": b.database_id }),
        json!({ "type": "plain_text", "name": "INSTANCE", "text": b.instance }),
        json!({ "type": "secret_text", "name": "DATA_KEY", "text": b.data_key }),
    ];
    if let Some(id) = b.catalog_id {
        bindings.push(json!({ "type": "d1", "name": "CATALOG", "id": id }));
    }
    if b.mail_import {
        bindings.push(json!({
            "type": "plain_text", "name": "MAIL_IMPORT_INSTANCE", "text": b.instance,
        }));
        // Cloudflare drops an unresolved inherit binding on a first upload. If an operator set
        // this secret on the Worker, later plans keep just this named binding.
        bindings.push(json!({ "type": "inherit", "name": "MAIL_IMPORT_KEY" }));
    }
    if let Some((backup, store_id, secret)) = b.backup {
        bindings.push(json!({
            "type": "plain_text", "name": "BACKUP",
            "text": json!({ "endpoint": backup.endpoint, "region": backup.region, "bucket": backup.bucket }).to_string(),
        }));
        bindings.push(json!({
            "type": "secrets_store_secret", "name": "B2_KEYS",
            "store_id": store_id, "secret_name": secret,
        }));
    }
    json!({
        "main_module": main,
        "compatibility_date": super::plan::COMPATIBILITY_DATE,
        "bindings": bindings,
    })
}

/// The upload binds exact secret names from the owning account's store. It carries no secret values.
pub fn bind_owned_ingest_sources(
    metadata: &mut serde_json::Value,
    sources: &[pigeon_ingest::source_credentials::Bound],
    store: &str,
) {
    if sources.is_empty() {
        return;
    }
    let Some(bindings) = metadata["bindings"].as_array_mut() else {
        return;
    };
    bindings.push(json!({
        "type": "plain_text", "name": pigeon_ingest::source_credentials::SOURCES_BINDING,
        "text": json!(sources).to_string(),
    }));
    for source in sources {
        bindings.push(json!({
            "type": "secrets_store_secret", "name": source.slot,
            "store_id": store, "secret_name": source.slot,
        }));
    }
}

/// The backup's first inventory generation: [`backup_generation_at`] rescan 0.
pub fn backup_generation(instance: &Instance) -> Option<String> {
    backup_generation_at(instance, 0)
}

/// The inventory generation of the backup's configuration after `rescan` owner-approved
/// rescans. Rescan 0 hashes exactly what it always has (`inventory-v1`, the destination and
/// the audit bucket), so a backup that was never rescanned keeps its generation and is not
/// inventoried again by itself; each rescan adds its number, and so is a new generation.
pub fn backup_generation_at(instance: &Instance, rescan: u32) -> Option<String> {
    let mut config = json!({
        "layout": "inventory-v1",
        "destination": crate::data_store::backup(instance)?,
        "audit": crate::data_store::backup_audit_bucket(instance)
    });
    if rescan > 0 {
        config["rescan"] = json!(rescan);
    }
    Some(pigeon_core::oauth::hash(&config.to_string()))
}

/// The generation the store's Worker binds as `BACKUP_GENERATION`, which every message on the
/// backup queue carries: the backup's [`backup_generation_at`] when there is a backup (so a
/// store with a backup and an export keeps its generation), else, for an export alone, one of
/// the export's own binding; `None` with neither.
pub fn queue_generation_at(instance: &Instance, rescan: u32) -> Option<String> {
    if crate::data_store::backup(instance).is_some() {
        return backup_generation_at(instance, rescan);
    }
    let export = crate::data_store::export_binding(instance)?;
    Some(pigeon_core::oauth::hash(
        &json!({ "layout": "export-queue-v1", "export": export.generation }).to_string(),
    ))
}

/// Bind the backup queue's producer and its `generation` ([`queue_generation_at`]), the one
/// the plan approved (a rescan's, or [`backup_generation`]), for a backup or an export.
pub fn bind_backup_inventory(
    metadata: &mut serde_json::Value,
    instance: &Instance,
    generation: Option<&str>,
) {
    if (crate::data_store::backup(instance).is_some()
        || crate::data_store::export(instance).is_some())
        && let Some(generation) = generation
        && let Some(bindings) = metadata["bindings"].as_array_mut()
    {
        let queue = datastore::backup_queue(&crate::data_store::store_name(instance));
        bindings.push(json!({ "type": "queue", "name": "BACKUP_QUEUE", "queue_name": queue }));
        bindings
            .push(json!({ "type": "plain_text", "name": "BACKUP_GENERATION", "text": generation }));
    }
}

/// Bind the Jobs bucket the Data planner verified is private and approved for this instance.
/// Bind the approved Data export (docs/plans/data-export.md): the `EXPORT` text the Worker
/// reads (bucket, mode, generation) and its B2 key from `slot` of the Secrets Store `store_id`.
pub fn bind_export(
    metadata: &mut serde_json::Value,
    export: Option<&pigeon_ingest::export::Binding>,
    store_id: &str,
    slot: &str,
) {
    let Some(bindings) = metadata["bindings"].as_array_mut() else {
        return;
    };
    bindings.retain(|b| {
        b["name"] != pigeon_ingest::export::BINDING
            && b["name"] != pigeon_ingest::export::KEYS_BINDING
    });
    let Some(export) = export else {
        return;
    };
    bindings.push(json!({
        "type": "plain_text", "name": pigeon_ingest::export::BINDING,
        "text": serde_json::to_string(export).unwrap_or_default(),
    }));
    bindings.push(json!({
        "type": "secrets_store_secret", "name": pigeon_ingest::export::KEYS_BINDING,
        "store_id": store_id, "secret_name": slot,
    }));
}

/// Bind the store's dehydrate state (docs/plans/data-dehydrate.md): the `DEHYDRATE` text the
/// Worker reads, and once dehydrated no `DATA` bucket, which is gone.
pub fn bind_dehydrate(
    metadata: &mut serde_json::Value,
    binding: Option<pigeon_ingest::dehydrate::Binding>,
) {
    let Some(binding) = binding else {
        return;
    };
    if let Some(bindings) = metadata["bindings"].as_array_mut() {
        if binding == pigeon_ingest::dehydrate::Binding::Dehydrated {
            bindings.retain(|b| !(b["name"] == "DATA" && b["type"] == "r2_bucket"));
        }
        bindings.retain(|b| b["name"] != pigeon_ingest::dehydrate::BINDING);
        bindings.push(json!({
            "type": "plain_text",
            "name": pigeon_ingest::dehydrate::BINDING,
            "text": binding.as_str(),
        }));
    }
}

pub fn bind_jobs_audit(metadata: &mut serde_json::Value, bucket: &str) {
    if let Some(bindings) = metadata["bindings"].as_array_mut()
        && !bindings
            .iter()
            .any(|binding| binding["name"] == "JOBS_AUDIT")
    {
        bindings.push(json!({ "type": "r2_bucket", "name": "JOBS_AUDIT", "bucket_name": bucket }));
    }
}

pub fn bind_backup_audit(metadata: &mut serde_json::Value, instance: &Instance) {
    if let Some(bucket) = crate::data_store::backup_audit_bucket(instance) {
        bind_jobs_audit(metadata, bucket);
        if let Some(bindings) = metadata["bindings"].as_array_mut() {
            bindings.push(
                json!({ "type": "plain_text", "name": "BACKUP_AUDIT_REQUIRED", "text": "1" }),
            );
        }
    }
}

/// The multipart body of an upload with several modules (a JS shim and its WASM).
pub fn multipart(
    boundary: &str,
    metadata: &serde_json::Value,
    parts: &[(String, String, Vec<u8>)],
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut text = |s: &str| out.extend_from_slice(s.as_bytes());
    text(&format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: \
         application/json\r\n\r\n{metadata}\r\n"
    ));
    for (name, content_type, bytes) in parts {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; \
                 filename=\"{name}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}
