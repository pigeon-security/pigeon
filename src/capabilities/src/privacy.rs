//! The public repo's boundary (AGENTS.md › Public repo): instance-identifying text is refused
//! before it enters the repository, whose `main` is mirrored to a public GitHub repository.
//!
//! The scan itself is [`pigeon_core::privacy`]. This module gives it its deny-list and its
//! input:
//!
//! - **The deny-list** ([`rules`]) is derived at runtime, on every scan, from what the platform
//!   already holds: every instance record (its id, worker, zones, account ids, bucket and
//!   connection names, provider project ids, addresses), every person's display name and every
//!   OAuth client id, plus the platform's own account, Secrets Store and GitHub App ids, plus
//!   the owner's private extra terms. It is never written anywhere: not to the repository, a
//!   log or an answer. Only its size is ever reported. Platform names and generic words are
//!   dropped ([`pigeon_core::privacy::exempt_term`]), and so are word-derived terms made of
//!   the platform's own vocabulary ([`vocabulary`], from the Workers map it was built with) or
//!   on the owner's private exempt list ([`crate::privacy_lists`]).
//! - **What is scanned** is what a push or a landing adds: each new commit's message and the
//!   lines it adds, and the net change from the base to the tip. Authors and committers are not
//!   scanned (authorship is exempt).
//!
//! Three places run it: `branch_push` refuses a bundle with findings before anything is
//! written; the Lander refuses a landing with findings when it checks it (a required gate, run
//! by the platform, not by CI); and `privacy_check` answers the findings of a branch or a bundle
//! without writing anything. Each names `file:line (kind)` and never the text that matched.

use pigeon_core::git::{self, Remote};
use pigeon_core::pack::{self, Objects};
use pigeon_core::privacy::{self, List, Lists, Report, Rules, Sources, Vocabulary};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::users::directory;

/// How many findings a refusal names before it counts the rest.
pub const SHOWN: usize = 40;

/// Keys whose string values in an instance record are whole identifiers: zones and domains,
/// accounts, buckets, connections, addresses and provider ids. The owner's exempt list never
/// drops one ([`Sources::named`]).
const NAMED_KEYS: &[&str] = &[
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
    "project_id",
    "client_id",
    "app_id",
    "installation_id",
    "server_id",
];

/// Keys whose string values in an instance record name it less directly: its Worker, its
/// repository and project. Dropped when made of the platform's own words, or exempt by the
/// owner ([`Sources::words`]).
const WORD_KEYS: &[&str] = &["worker", "owner", "repo", "namespace", "project"];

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

/// The Workers map this Worker was built with: the platform's own vocabulary
/// ([`vocabulary`]).
const WORKERS_MAP: &str = include_str!("../../../ci/workers.toml");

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

/// Whether `s` is an email address: something, `@`, and a domain with a dot.
fn looks_email(s: &str) -> bool {
    s.rsplit_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && domain.contains('.') && !domain.starts_with('.')
    })
}

fn collect(v: &Value, key: &str, in_connections: bool, out: &mut Sources) {
    match v {
        Value::String(s) if s.is_empty() => {}
        Value::String(s) => {
            let at = s.contains('@') && !s.contains(char::is_whitespace);
            if looks_hex_id(s) || looks_uuid(s) || (at && looks_email(s)) {
                out.fixed.push(s.clone());
            } else if NAMED_KEYS.contains(&key)
                || (in_connections && CONNECTION_KEYS.contains(&key))
            {
                out.named.push(s.clone());
            } else if WORD_KEYS.contains(&key) || at {
                // Another value with an `@`, such as a template's `<name>@<version>`.
                out.words.push(s.clone());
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

/// What an instance record (as stored: the layout JSON) gives the deny-list, by kind: its id
/// (fixed) and the parts of a namespaced id (words); every 32-hex id, UUID or email address it
/// holds (fixed); the values of its identifier keys ([`NAMED_KEYS`]) and every name inside its
/// `connections` (named); the values of [`WORD_KEYS`] (words).
pub fn record_sources(record: &Value, out: &mut Sources) {
    if let Some(id) = record["id"].as_str() {
        out.fixed.push(id.to_string());
        // An id with a namespace (`owner/name`) also denies its parts.
        if id.contains('/') {
            out.words.extend(id.split('/').map(str::to_string));
        }
    }
    collect(record, "", false, out);
}

/// Every deny-list term an instance record gives, of every kind ([`record_sources`]).
pub fn record_terms(record: &Value) -> Vec<String> {
    let mut s = Sources::default();
    record_sources(record, &mut s);
    s.fixed.into_iter().chain(s.named).chain(s.words).collect()
}

/// What people's display names give the deny-list: each whole name (fixed), and each word of
/// it four letters or longer (words).
pub fn people_sources(names: &[String], out: &mut Sources) {
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        out.fixed.push(n.to_string());
        out.words.extend(
            n.split(|c: char| c.is_whitespace() || c == ',')
                .filter(|w| w.chars().count() >= 4 && w.chars().all(char::is_alphabetic))
                .map(str::to_string),
        );
    }
}

/// Every deny-list term people's display names give ([`people_sources`]).
pub fn people_terms(names: &[String]) -> Vec<String> {
    let mut s = Sources::default();
    people_sources(names, &mut s);
    s.fixed.into_iter().chain(s.words).collect()
}

/// Where the terms come from: instance records, people's names and the platform's own
/// identifiers (account, Secrets Store, GitHub App and OAuth client ids, fixed).
pub fn sources_from(records: &[Value], people: &[String], accounts: &[String]) -> Sources {
    let mut s = Sources::default();
    for r in records {
        record_sources(r, &mut s);
    }
    people_sources(people, &mut s);
    s.fixed.extend(accounts.iter().cloned());
    s
}

/// The rules from what the platform holds, with no vocabulary and no lists of the owner's.
pub fn rules_from(records: &[Value], people: &[String], accounts: &[String]) -> Rules {
    Rules::derive(
        &sources_from(records, people, accounts),
        &Vocabulary::default(),
        &Lists::default(),
    )
}

/// The platform's own vocabulary, derived at run time: everything the Workers map it was
/// built with names (Workers, scripts, directories, paths, queues, container classes), and the
/// templates a record may name for a site. Words made of it never become deny-list terms.
pub fn vocabulary() -> Vocabulary {
    let mut v = Vocabulary::default();
    let map =
        pigeon_core::lanes::parse(WORKERS_MAP).unwrap_or_else(|_| crate::land::merge::fallback());
    v.add_map(&map);
    for t in crate::instances::record::HOME_TEMPLATES {
        v.add_id(t);
    }
    v
}

/// What the Directory's instance records, people and OAuth clients and the platform's own
/// configuration ([`CONFIG_VARS`]) give the deny-list, as of now. Never kept.
pub async fn sources(env: &Env) -> Result<Sources> {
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
    Ok(sources_from(&records, &people, &config))
}

/// The entries of a list as a setting holds them: a JSON array of strings. Pure.
pub fn parse_list(kept: &Value) -> Vec<String> {
    let parsed: Value = match kept {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        other => other.clone(),
    };
    parsed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect()
}

/// One of the owner's lists, from the Directory. Never answered, logged or committed.
pub async fn list(env: &Env, which: List) -> Result<Vec<String>> {
    let kept = directory(env, "setting.get", json!({ "key": which.setting() })).await?;
    Ok(parse_list(&kept))
}

/// The owner's two lists, from the Directory.
pub async fn lists(env: &Env) -> Result<Lists> {
    Ok(Lists::new(
        list(env, List::Exempt).await?,
        list(env, List::Terms).await?,
    ))
}

/// The rules as of now: the records' terms ([`sources`]), less the platform's own vocabulary
/// ([`vocabulary`]) and the owner's exempt list, plus the owner's extra terms. Never kept.
pub async fn rules(env: &Env) -> Result<Rules> {
    let sources = sources(env).await?;
    let lists = lists(env).await?;
    Ok(Rules::derive(&sources, &vocabulary(), &lists))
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
