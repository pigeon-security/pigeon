//! The public repo's boundary (AGENTS.md › Public repo): instance-identifying text is refused
//! before it enters the repository, whose `main` is mirrored to a public GitHub repository.
//!
//! The scan itself is [`pigeon_core::privacy`]. This module gives it its deny-list and its
//! input:
//!
//! - **The deny-list** ([`rules`]) is derived at runtime, on every scan, from what the platform
//!   already holds: every instance record (its id, worker, zones, account ids, bucket and
//!   connection names, provider project ids, addresses), every person's display name and every
//!   OAuth client id, plus the platform's own account, Secrets Store and GitHub App ids. It is never written anywhere: not to the repository, a log or an answer. Only
//!   its size is ever reported. Platform names and generic words are dropped
//!   ([`pigeon_core::privacy::exempt_term`]).
//! - **What is scanned** is what a push or a landing adds: each new commit's message and the
//!   lines it adds, and the net change from the base to the tip. Authors and committers are not
//!   scanned (authorship is exempt).
//!
//! Three places run it: `branch_push` refuses a bundle with findings before anything is
//! written; the Lander refuses a landing with findings when it checks it (a required gate, run
//! by the platform, not by CI); and `privacy_check` answers the findings of a branch or a bundle
//! without writing anything. Each names `file:line (kind)` and never the text that matched.

use std::collections::BTreeSet;

use pigeon_core::git::{self, Remote};
use pigeon_core::pack::{self, Objects};
use pigeon_core::privacy::{self, Report, Rules};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::users::directory;

/// How many findings a refusal names before it counts the rest.
pub const SHOWN: usize = 40;

/// Keys whose string values in an instance record identify it: workers, zones, accounts,
/// buckets, connections, addresses, repositories.
const RECORD_KEYS: &[&str] = &[
    "worker",
    "zones",
    "zone",
    "account_id",
    "account",
    "bucket",
    "buckets",
    "connection",
    "address",
    "addresses",
    "domain",
    "domains",
    "owner",
    "repo",
    "namespace",
    "project",
    "project_id",
    "client_id",
    "app_id",
    "installation_id",
    "server_id",
];

/// The platform's own configuration that identifies it: its account, Secrets Store and GitHub
/// App. Read from the environment at runtime.
const CONFIG_VARS: &[&str] = &[
    "CF_ACCOUNT_ID",
    "CF_SECRETS_STORE_ID",
    "GITHUB_APP_ID",
    "GITHUB_APP_CLIENT_ID",
];

/// Keys that name an item inside a record's `connections`.
const CONNECTION_KEYS: &[&str] = &["id", "name", "label", "bucket"];

fn looks_hex_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `s` is a UUID (8-4-4-4-12 hex), such as a provider's project id.
fn looks_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn collect(v: &Value, key: &str, in_connections: bool, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            let pick = RECORD_KEYS.contains(&key)
                || (in_connections && CONNECTION_KEYS.contains(&key))
                || looks_hex_id(s)
                || looks_uuid(s)
                || (s.contains('@') && !s.contains(char::is_whitespace));
            if pick && !s.is_empty() {
                out.push(s.clone());
            }
        }
        Value::Array(items) => {
            for i in items {
                collect(i, key, in_connections, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect(v, k, in_connections || key == "connections", out);
            }
        }
        _ => {}
    }
}

/// The deny-list terms an instance record (as stored: the layout JSON) gives: its id, and the
/// values of its identifying keys ([`RECORD_KEYS`]) anywhere in it, every name inside its
/// `connections`, and every 32-hex id, UUID or email address it holds.
pub fn record_terms(record: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(id) = record["id"].as_str() {
        out.push(id.to_string());
        // An id with a namespace (`owner/name`) also denies its parts.
        out.extend(id.split('/').map(str::to_string));
    }
    collect(record, "", false, &mut out);
    out
}

/// The deny-list terms people's display names give: each whole name, and each word of it four
/// letters or longer.
pub fn people_terms(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        out.push(n.to_string());
        out.extend(
            n.split(|c: char| c.is_whitespace() || c == ',')
                .filter(|w| w.chars().count() >= 4 && w.chars().all(char::is_alphabetic))
                .map(str::to_string),
        );
    }
    out
}

/// The rules from what the platform holds: instance records, people's names and its own
/// identifiers (account, Secrets Store, GitHub App and OAuth client ids).
pub fn rules_from(records: &[Value], people: &[String], accounts: &[String]) -> Rules {
    let mut terms: BTreeSet<String> = BTreeSet::new();
    for r in records {
        terms.extend(record_terms(r));
    }
    terms.extend(people_terms(people));
    terms.extend(accounts.iter().cloned());
    Rules::new(terms)
}

/// The rules as of now: read from the Directory's instance records, people and OAuth clients,
/// and the platform's own configuration ([`CONFIG_VARS`]). Never kept.
pub async fn rules(env: &Env) -> Result<Rules> {
    let mut records = Vec::new();
    for i in crate::instances::all(env).await? {
        records.push(serde_json::to_value(&i)?);
    }
    let listed = directory(env, "people.list", json!({})).await?;
    let people: Vec<String> = listed["people"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect();
    let mut config: Vec<String> = CONFIG_VARS
        .iter()
        .filter_map(|n| env.var(n).ok().map(|v| v.to_string()))
        .collect();
    let clients = directory(env, "oauth.clients", json!({})).await?;
    config.extend(
        clients
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["id"].as_str().map(str::to_string)),
    );
    Ok(rules_from(&records, &people, &config))
}

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// Why `report` refuses, if it has findings: `file:line (kind)` each, never the text.
pub fn refusal(report: &Report) -> Option<String> {
    (!report.clean()).then(|| {
        format!(
            "the privacy check found {} instance-identifying line(s) (AGENTS.md › Public repo): \
             {}. Replace each with a generic placeholder (tenant-a, home-a, Person B, \
             example.test, 00000000000000000000000000000001, example-source-bucket) and push \
             again; privacy_check scans without writing",
            report.findings.len(),
            privacy::summary(&report.findings, SHOWN)
        )
    })
}

/// The answer of a scan, for `privacy_check`: findings and counts, never the deny-list.
pub fn answer(report: &Report, rules: &Rules, tip: &str) -> Value {
    json!({
        "clean": report.clean(),
        "tip": tip,
        "findings": report.findings,
        "commits": report.commits,
        "files": report.files,
        "skipped": report.skipped,
        "deny_terms": rules.len(),
        "refusal": refusal(report),
    })
}

/// Adds to `objects` what `wants` reach one commit deep, whole (trees and blobs).
async fn fetch_whole(
    remote: &Remote,
    caps: &[String],
    wants: &[String],
    objects: &mut Objects,
) -> Result<()> {
    if wants.is_empty() {
        return Ok(());
    }
    let got = git::fetch_with(remote, caps, wants, &[], None, Some(1)).await?;
    let more = pack::objects(&got.pack).map_err(bad)?;
    objects.by_id.extend(more.by_id);
    Ok(())
}

/// Scans what `tip` adds to `base` in `remote`: `objects` holds `base`'s tree and blobs when
/// `base_whole`, else they are fetched; the commits between are fetched whole and added to
/// `objects`.
pub async fn scan_range(
    remote: &Remote,
    caps: &[String],
    objects: &mut Objects,
    base: &str,
    base_whole: bool,
    tip: &str,
    rules: &Rules,
) -> Result<Report> {
    if base == tip {
        return Ok(Report::default());
    }
    if !base_whole {
        fetch_whole(remote, caps, &[base.to_string()], objects).await?;
    }
    let got = git::fetch_with(
        remote,
        caps,
        &[tip.to_string()],
        &[base.to_string()],
        None,
        None,
    )
    .await?;
    let range = pack::objects_with(&got.pack, objects).map_err(bad)?;
    objects.by_id.extend(range.by_id);
    let commits = privacy::new_commits(objects, tip, &[base.to_string()]);
    privacy::scan_commits(objects, &commits, Some(base), tip, rules).map_err(bad)
}

/// Scans a bundle's commits (`pack`, usually thin, its tip and prerequisites): the
/// prerequisites are fetched from `remote` whole, one commit deep, so the pack's deltas resolve
/// and what each commit adds can be told.
pub async fn scan_bundle(
    remote: &Remote,
    caps: &[String],
    pack_data: &[u8],
    prerequisites: &[String],
    tip: &str,
    rules: &Rules,
) -> Result<Report> {
    let mut objects = Objects {
        by_id: Default::default(),
        unresolved: 0,
    };
    fetch_whole(remote, caps, prerequisites, &mut objects).await?;
    let carried = pack::objects_with(pack_data, &objects).map_err(bad)?;
    objects.by_id.extend(carried.by_id);
    scan_objects(&objects, prerequisites, tip, rules)
}

/// [`scan_bundle`]'s scan, once every object is at hand: the commits from `tip` down to the
/// prerequisites, and the net change from the one prerequisite when there is exactly one.
pub fn scan_objects(
    objects: &Objects,
    prerequisites: &[String],
    tip: &str,
    rules: &Rules,
) -> Result<Report> {
    let commits = privacy::new_commits(objects, tip, prerequisites);
    let base = match prerequisites {
        [one] => Some(one.as_str()),
        _ => None,
    };
    privacy::scan_commits(objects, &commits, base, tip, rules).map_err(bad)
}
