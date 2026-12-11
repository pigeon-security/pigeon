//! Releasing what an instance holds and its record no longer names: a custom domain it
//! attached, or a zone whose mail it took (`instance_plan {release: [...]}`;
//! docs/plans/tenant-zone-ownership.md). Released, a hostname or zone is the account's again,
//! to give to another instance or platform; nothing that still serves the record is released.

use std::collections::BTreeSet;

use serde_json::Value;

use super::plan::{Ledger, Release, Step};
use super::record::{Instance, Target};

/// What a release needs to know of the account: per hostname, its custom domains as Cloudflare
/// lists them; per mail zone, its id.
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub domains: Vec<(String, Vec<Value>)>,
    pub zones: Vec<(String, String)>,
}

/// The names to release, each checked against what the instance holds and its record names.
/// A name that is both one of its custom domains and a mail zone is released as both.
pub fn wanted(
    record: &Instance,
    ledger: &Ledger,
    names: &[String],
) -> std::result::Result<BTreeSet<String>, String> {
    let names: BTreeSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let hosts: BTreeSet<String> = record
        .sites
        .iter()
        .flat_map(|site| &site.targets)
        .filter_map(|target| match target {
            Target::Domain { hostname }
            | Target::Zone { hostname, .. }
            | Target::PathMount { hostname, .. } => Some(hostname.to_ascii_lowercase()),
            _ => None,
        })
        .chain(
            record
                .redirects
                .iter()
                .map(|redirect| redirect.host.to_ascii_lowercase()),
        )
        .collect();
    let mail = crate::email::domain(record);
    let within = |host: &str, zone: &str| host == zone || host.ends_with(&format!(".{zone}"));
    for name in &names {
        if !pigeon_core::workers::valid_hostname(name) {
            return Err(format!("{name} is not a host name."));
        }
        let domain = ledger.domains.iter().any(|d| d == name);
        let zone = ledger.email_zones.iter().any(|z| z == name);
        if !domain && !zone {
            return Err(format!(
                "{name} is neither a custom domain nor a mail zone this instance holds."
            ));
        }
        if domain && hosts.contains(name) {
            return Err(format!(
                "The record still serves {name}: change the record first, then release it."
            ));
        }
        if zone {
            if record.zones.iter().any(|z| z.eq_ignore_ascii_case(name))
                || mail.as_deref().is_some_and(|mail| within(mail, name))
            {
                return Err(format!(
                    "The record still names {name} for its mail: change the record first, then \
                     release it."
                ));
            }
            // A kept custom domain in the zone would be outside every zone the instance holds.
            if let Some(kept) = ledger.domains.iter().find(|d| {
                within(d, name) && !names.contains(*d) && !record.zones.iter().any(|z| within(d, z))
            }) {
                return Err(format!(
                    "{kept} is a custom domain in {name}: release it with the zone."
                ));
            }
        }
    }
    Ok(names)
}

/// The steps that release `names`, from what the account has now. Custom domains first, then
/// mail zones.
pub fn steps(
    ledger: &Ledger,
    names: &BTreeSet<String>,
    live: &Live,
) -> std::result::Result<Vec<Step>, String> {
    let workers: BTreeSet<&str> = ledger.workers.iter().map(|(n, _)| n.as_str()).collect();
    let mut out = Vec::new();
    for name in names.iter().filter(|n| ledger.domains.contains(n)) {
        let listed = live
            .domains
            .iter()
            .find(|(host, _)| host == name)
            .map(|(_, listed)| listed.as_slice())
            .unwrap_or_default();
        let ours: Vec<&Value> = listed
            .iter()
            .filter(|d| {
                d["hostname"].as_str() == Some(name.as_str())
                    && d["service"].as_str().is_some_and(|s| workers.contains(s))
            })
            .collect();
        let attachment = match ours.as_slice() {
            [] => None,
            [domain] => {
                let field = |key: &str| {
                    domain[key]
                        .as_str()
                        .filter(|v| pigeon_core::workers::valid_segment(v))
                        .map(str::to_owned)
                };
                match (field("service"), field("zone_id"), field("id")) {
                    (Some(worker), Some(zone_id), Some(provider_id)) => Some(Release {
                        worker,
                        zone_id,
                        provider_id,
                    }),
                    _ => return Err(format!("{name}'s custom domain has no provider identity.")),
                }
            }
            _ => return Err(format!("{name} has more than one custom domain.")),
        };
        out.push(Step::ReleaseDomain {
            hostname: name.clone(),
            attachment,
        });
    }
    for name in names.iter().filter(|n| ledger.email_zones.contains(n)) {
        let zone_id = live
            .zones
            .iter()
            .find(|(zone, _)| zone == name)
            .map(|(_, id)| id.clone())
            .ok_or_else(|| format!("{name} is not a zone in the account."))?;
        out.push(Step::ReleaseMailZone {
            zone: name.clone(),
            zone_id,
        });
    }
    Ok(out)
}

/// Whether `listed`, the custom domains of `hostname` as Cloudflare lists them now, still has
/// the attachment the plan approved, and only it among the instance's Workers. Pure.
pub fn unchanged(
    hostname: &str,
    attachment: Option<&Release>,
    listed: &[Value],
    ledger: &Ledger,
) -> bool {
    let ours: Vec<&Value> = listed
        .iter()
        .filter(|d| {
            d["hostname"].as_str() == Some(hostname)
                && d["service"]
                    .as_str()
                    .is_some_and(|s| ledger.workers.iter().any(|(n, _)| n == s))
        })
        .collect();
    match (attachment, ours.as_slice()) {
        (None, []) => true,
        (Some(release), [domain]) => {
            domain["service"].as_str() == Some(release.worker.as_str())
                && domain["zone_id"].as_str() == Some(release.zone_id.as_str())
                && domain["id"].as_str() == Some(release.provider_id.as_str())
        }
        _ => false,
    }
}
