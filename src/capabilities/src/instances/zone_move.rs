//! The zone move of a moved instance (docs/plans/instance-account-move.md): a read-only planner
//! that snapshots the zone in the source account into the Directory and answers the ordered
//! checklist, and one passkey-approved apply per provider write: `copy` (the Data store's
//! bucket and D1 into the destination, verified, and its forward destinations added there) and
//! `recreate` (the snapshot's DNS records the destination zone lacks). The Registrar move itself
//! is the owner's, in the Cloudflare dashboard; Email Routing and custom domains come back with
//! the instance's own `instance_plan`/`instance_apply` in the destination.

use std::collections::BTreeSet;

use pigeon_core::{Account, cloudflare::call, oauth::hash, r2};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worker::{Error, Method, Result};

use super::{
    Context,
    account_move::{self, Moved},
    record::{Instance, Target},
    tenancy::{self, Kind, Resource},
};
use crate::{
    linked,
    membership::{self, Role},
    users::{User, directory, person_of},
};

pub const PLAN: &str = "zone_move_plan";
pub const APPLY: &str = "zone_move_apply";
pub const COPY: &str = "copy";
pub const RECREATE: &str = "recreate";
pub const INTENT: &str = "zone_move_v1";
const PENDING_MS: i64 = 30 * 60_000;
/// The most objects one copy carries: a mail store of a few dozen messages fits many times.
pub const MAX_OBJECTS: usize = 200;
/// The most bytes of one object a copy holds in memory.
pub const MAX_OBJECT_BYTES: usize = 32 * 1024 * 1024;
/// The most rows one copy carries across all tables.
pub const MAX_ROWS: usize = 20_000;
/// D1 binds at most 100 parameters to one statement.
pub const MAX_PARAMS: usize = 90;
/// The zone settings the snapshot keeps, for the owner to compare after the move.
pub const SETTINGS: &[&str] = &[
    "ssl",
    "always_use_https",
    "min_tls_version",
    "tls_1_3",
    "automatic_https_rewrites",
    "http3",
    "security_level",
];

fn bad(reason: &str) -> Error {
    Error::RustError(reason.into())
}

pub fn snapshot_key(instance: &str) -> String {
    format!("zone-move:{instance}")
}

pub fn copy_key(instance: &str) -> String {
    format!("zone-move-copy:{instance}")
}

pub fn recreate_key(instance: &str) -> String {
    format!("zone-move-recreate:{instance}")
}

// ---- pure ----

/// One DNS record as the snapshot keeps it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DnsRecord {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub ttl: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxied: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u64>,
    /// Made by Cloudflare for a product (a Worker custom domain, Email Routing): it comes back
    /// with that product, never copied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
}

impl DnsRecord {
    /// A record as Cloudflare's DNS API answers it.
    pub fn from_api(row: &Value) -> Option<Self> {
        Some(Self {
            kind: row["type"].as_str()?.to_ascii_uppercase(),
            name: row["name"].as_str()?.to_ascii_lowercase(),
            content: row["content"].as_str()?.to_string(),
            ttl: row["ttl"].as_u64().unwrap_or(1),
            proxied: row["proxied"].as_bool(),
            priority: row["priority"].as_u64(),
            managed: row["meta"]["read_only"] == true
                || row["meta"]["email_routing"] == true
                || row["meta"]["origin_worker_id"].is_string(),
        })
    }
}

/// A zone in the source account, as the planner snapshots it before the Registrar move.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Snapshot {
    pub zone: String,
    pub zone_id: String,
    pub account: String,
    pub taken_ms: i64,
    pub dns: Vec<DnsRecord>,
    /// [`SETTINGS`] by id, or null when the link could not read them.
    pub settings: Value,
    /// The zone's rulesets (id, name, phase, kind), or null when unreadable.
    pub rulesets: Value,
    /// Email Routing: `routing`, `catch_all` and `rules` as Cloudflare answered them.
    pub email: Value,
    /// The source account's forward destinations: email and whether verified.
    pub destinations: Vec<Value>,
}

/// The snapshot's records that the destination zone should hold: not Cloudflare-managed, not
/// the zone's NS or SOA, not the address of a hostname a Worker custom domain serves, and not Email Routing's
/// own MX, SPF and DKIM, which turning Email Routing on adds again.
pub fn portable(dns: &[DnsRecord], zone: &str, hostnames: &[String]) -> Vec<DnsRecord> {
    let zone = zone.to_ascii_lowercase();
    dns.iter()
        .filter(|r| !r.managed)
        .filter(|r| r.kind != "SOA" && !(r.kind == "NS" && r.name == zone))
        .filter(|r| {
            !(matches!(r.kind.as_str(), "A" | "AAAA" | "CNAME")
                && hostnames.iter().any(|h| h.eq_ignore_ascii_case(&r.name)))
        })
        .filter(|r| {
            !(r.kind == "MX"
                && r.content
                    .to_ascii_lowercase()
                    .ends_with(".mx.cloudflare.net"))
        })
        .filter(|r| {
            !(r.kind == "TXT"
                && r.name == zone
                && r.content.contains("include:_spf.mx.cloudflare.net"))
        })
        .filter(|r| {
            !(r.kind == "TXT"
                && r.name.starts_with("cf20")
                && r.name.ends_with(&format!("._domainkey.{zone}")))
        })
        .cloned()
        .collect()
}

/// What recreating `wanted` in a zone holding `seen` does: records to create, how many are
/// there already, and the names it leaves alone because a different record holds them.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DnsActions {
    pub create: Vec<DnsRecord>,
    pub present: usize,
    pub conflicts: Vec<String>,
}

pub fn dns_actions(wanted: &[DnsRecord], seen: &[DnsRecord]) -> DnsActions {
    let mut out = DnsActions::default();
    for record in wanted {
        let same_name = |r: &&DnsRecord| r.name.eq_ignore_ascii_case(&record.name);
        if seen
            .iter()
            .filter(same_name)
            .any(|r| r.kind == record.kind && r.content.eq_ignore_ascii_case(&record.content))
        {
            out.present += 1;
            continue;
        }
        let blocked = seen.iter().filter(same_name).any(|r| {
            r.kind == "CNAME"
                || record.kind == "CNAME"
                || (r.kind == record.kind && record.kind == "A" && r.proxied != record.proxied)
        });
        if blocked {
            out.conflicts.push(format!(
                "{} {} ({})",
                record.kind, record.name, record.content
            ));
        } else {
            out.create.push(record.clone());
        }
    }
    out
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A table's or index's `CREATE` statement made safe to run on a database that may already
/// have it. Triggers, views, virtual and WITHOUT ROWID tables are refused: the copy carries
/// plain tables and their indexes only.
pub fn idempotent_create(sql: &str) -> std::result::Result<String, String> {
    let trimmed = sql.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.contains("WITHOUT ROWID") {
        return Err("A WITHOUT ROWID table is outside what the copy carries.".into());
    }
    for (plain, keep) in [
        ("CREATE TABLE IF NOT EXISTS ", true),
        ("CREATE INDEX IF NOT EXISTS ", true),
        ("CREATE UNIQUE INDEX IF NOT EXISTS ", true),
        ("CREATE TABLE ", false),
        ("CREATE INDEX ", false),
        ("CREATE UNIQUE INDEX ", false),
    ] {
        if upper.starts_with(plain) {
            if keep {
                return Ok(trimmed.into());
            }
            let head = &plain[..plain.len() - 1];
            return Ok(format!("{head} IF NOT EXISTS {}", &trimmed[plain.len()..]));
        }
    }
    Err("Only plain tables and indexes are copied; a trigger, view or virtual table needs a decision.".into())
}

/// `rows` of `table` as `INSERT OR IGNORE` statements of at most [`MAX_PARAMS`] parameters each:
/// an existing row with the same key is never overwritten. Only text, numbers and nulls.
pub fn insert_batches(
    table: &str,
    columns: &[String],
    rows: &[Value],
) -> std::result::Result<Vec<(String, Vec<Value>)>, String> {
    if !identifier(table) || columns.is_empty() || !columns.iter().all(|c| identifier(c)) {
        return Err(format!("Table {table} has a name the copy does not carry."));
    }
    if columns.len() > MAX_PARAMS {
        return Err(format!(
            "Table {table} has too many columns for one statement."
        ));
    }
    let per = (MAX_PARAMS / columns.len()).max(1);
    let names = columns
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(",");
    let one = format!("({})", vec!["?"; columns.len()].join(","));
    let mut out = Vec::new();
    for chunk in rows.chunks(per) {
        let mut params = Vec::new();
        for row in chunk {
            for column in columns {
                let value = row.get(column).cloned().unwrap_or(Value::Null);
                if value.is_array() || value.is_object() {
                    return Err(format!(
                        "Table {table} holds a value the copy does not carry."
                    ));
                }
                params.push(value);
            }
        }
        let values = vec![one.as_str(); chunk.len()].join(",");
        out.push((
            format!("INSERT OR IGNORE INTO \"{table}\" ({names}) VALUES {values}"),
            params,
        ));
    }
    Ok(out)
}

/// A row's `columns`, canonically.
fn row_key(row: &Value, columns: &[String]) -> String {
    Value::Array(
        columns
            .iter()
            .map(|c| row.get(c).cloned().unwrap_or(Value::Null))
            .collect(),
    )
    .to_string()
}

/// How many `source` rows the destination does not hold exactly (by every source column).
pub fn missing_rows(source: &[Value], destination: &[Value], columns: &[String]) -> usize {
    let held: BTreeSet<String> = destination.iter().map(|r| row_key(r, columns)).collect();
    source
        .iter()
        .filter(|r| !held.contains(&row_key(r, columns)))
        .count()
}

/// What the planner observed, for [`checklist`].
#[derive(Clone, Debug, Default, Serialize)]
pub struct ZoneState {
    pub zone: String,
    /// The instance is linked to the destination account.
    pub linked: bool,
    /// The destination re-review is done for this record version.
    pub reviewed: bool,
    /// Zones the destination re-review has not seen active yet.
    pub arriving: Vec<String>,
    pub snapshot: bool,
    /// The zone is still in the source account.
    pub in_source: bool,
    /// The zone's status in the destination, when it is there.
    pub destination_status: Option<String>,
    /// A copy completed and verified (its receipt).
    pub copied: Option<Value>,
    /// The record's forward destinations in the destination account: verified or not, absent.
    pub destinations: Vec<(String, Option<bool>)>,
    /// From the snapshot, once the zone is active in the destination.
    pub dns: Option<DnsActions>,
    /// Each custom domain and whether it is attached to the moved Worker.
    pub domains: Vec<(String, bool)>,
    /// Email Routing on and catch-all to the moved mail Worker, in the destination.
    pub mail: Option<bool>,
    /// The staged bucket still holds the stage's live release.
    pub release: Option<bool>,
}

fn item(step: &str, who: &str, done: bool, detail: String, tool: Option<&str>) -> Value {
    json!({"step": step, "who": who, "status": if done {"done"} else {"pending"},
           "detail": detail, "tool": tool})
}

/// The owner's ordered checklist for the zone move, from what was observed.
pub fn checklist(s: &ZoneState) -> Vec<Value> {
    let zone_active = s.destination_status.as_deref() == Some("active");
    let destinations_ok =
        !s.destinations.is_empty() && s.destinations.iter().all(|(_, v)| *v == Some(true));
    let dns_done = s
        .dns
        .as_ref()
        .is_some_and(|d| d.create.is_empty() && d.conflicts.is_empty());
    let domains_done = !s.domains.is_empty() && s.domains.iter().all(|(_, on)| *on);
    vec![
        item("link", "owner", s.linked,
            "Link the moved instance to the destination account (Cloudflare link → Link).".into(), None),
        item("review", "owner (passkey)", s.reviewed,
            "Review incumbent changes in the destination's Cloudflare link panel.".into(),
            Some(tenancy::conversion::REVIEW_TOOL)),
        item("snapshot", "pigeon", s.snapshot,
            format!("Snapshot {} in the source account (DNS, settings, rulesets, Email Routing, destinations).", s.zone),
            Some(PLAN)),
        item("copy", "pigeon (passkey)", s.copied.is_some(),
            "Copy the Data bucket and D1 into the destination and verify them; add the forward destinations there.".into(),
            Some(APPLY)),
        item("destination", "owner (mailbox)", destinations_ok,
            "Open the verification link Cloudflare emails to each forward destination for the destination account.".into(),
            None),
        item("registrar", "owner (dashboard)", zone_active && !s.in_source,
            format!("Add {} as a site in the destination account, turn off DNSSEC, then move the Registrar domain from the source account (Manage Domain → Configuration → Move) and accept it in the destination (Manage Domains → View Actions).", s.zone),
            None),
        item("rereview", "owner (passkey)", zone_active && s.arriving.is_empty() && s.reviewed,
            "Once the zone is active in the destination, review incumbent changes again so its zone is recorded.".into(),
            Some(tenancy::conversion::REVIEW_TOOL)),
        item("recreate", "pigeon (passkey)", dns_done,
            match &s.dns {
                Some(d) => format!("{} records to create, {} present, {} left for you: {}.", d.create.len(), d.present, d.conflicts.len(), d.conflicts.join("; ")),
                None => "Waits for the zone to be active in the destination.".into(),
            },
            Some(APPLY)),
        item("apply", "pigeon (passkey)", domains_done && s.mail == Some(true),
            "instance_plan, then instance_apply: the full Worker (site, inline Data store, mail handler), its custom domains and Email Routing in the destination.".into(),
            Some("instance_plan")),
        item("final_copy", "pigeon (passkey)", false,
            "Copy again once mail arrives in the destination: mail that reached the source after the first copy comes across; nothing is overwritten.".into(),
            Some(APPLY)),
        item("verify", "pigeon", domains_done && s.mail == Some(true) && s.release == Some(true) && destinations_ok,
            "The staged live release, the custom domains on the moved Worker, Email Routing to it, and verified destinations.".into(),
            Some(PLAN)),
        item("cleanup", "owner (later)", false,
            "The source account's Worker, buckets and D1 stay until a separate cleanup approval.".into(),
            None),
    ]
}

// ---- provider ----

fn bearer(account: &Account) -> Result<&str> {
    account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The linked grant is unavailable."))
}

async fn zone_row(account: &Account, zone: &str) -> Result<Option<Value>> {
    let found = call(
        bearer(account)?,
        Method::Get,
        &format!("/zones?account.id={}&name={zone}", account.id),
        None,
    )
    .await?;
    Ok(found
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == zone))
        .cloned())
}

async fn dns_records(token: &str, zone_id: &str) -> Result<Vec<DnsRecord>> {
    let rows = call(
        token,
        Method::Get,
        &format!("/zones/{zone_id}/dns_records?per_page=1000"),
        None,
    )
    .await?;
    let rows = rows
        .as_array()
        .ok_or_else(|| bad("Cloudflare did not list the zone's DNS records."))?;
    if rows.len() >= 1000 {
        return Err(bad("The zone holds too many DNS records for one snapshot."));
    }
    Ok(rows.iter().filter_map(DnsRecord::from_api).collect())
}

async fn optional(token: &str, path: &str) -> Value {
    call(token, Method::Get, path, None)
        .await
        .unwrap_or(Value::Null)
}

/// Snapshot `zone` while it is in the source account; `None` once it has left.
async fn take_snapshot(source: &Account, zone: &str, time: i64) -> Result<Option<Snapshot>> {
    let Some(row) = zone_row(source, zone).await? else {
        return Ok(None);
    };
    if row["status"] != "active" {
        return Ok(None);
    }
    let zone_id = row["id"]
        .as_str()
        .ok_or_else(|| bad("The source zone has no id."))?
        .to_string();
    let token = bearer(source)?;
    let dns = dns_records(token, &zone_id).await?;
    let settings = match call(
        token,
        Method::Get,
        &format!("/zones/{zone_id}/settings"),
        None,
    )
    .await
    {
        Ok(rows) => Value::Object(
            rows.as_array()
                .into_iter()
                .flatten()
                .filter(|s| s["id"].as_str().is_some_and(|id| SETTINGS.contains(&id)))
                .filter_map(|s| Some((s["id"].as_str()?.to_string(), s["value"].clone())))
                .collect(),
        ),
        Err(_) => Value::Null,
    };
    let rulesets = optional(token, &format!("/zones/{zone_id}/rulesets")).await;
    let rulesets = match rulesets.as_array() {
        Some(rows) => Value::Array(
            rows.iter()
                .map(|r| json!({"id": r["id"], "name": r["name"], "phase": r["phase"], "kind": r["kind"]}))
                .collect(),
        ),
        None => Value::Null,
    };
    let base = format!("/zones/{zone_id}/email/routing");
    let email = json!({
        "routing": optional(token, &base).await,
        "catch_all": optional(token, &format!("{base}/rules/catch_all")).await,
        "rules": optional(token, &format!("{base}/rules")).await,
    });
    let destinations = optional(
        token,
        &format!("/accounts/{}/email/routing/addresses", source.id),
    )
    .await
    .as_array()
    .into_iter()
    .flatten()
    .map(|d| json!({"email": d["email"], "verified": d["verified"].is_string()}))
    .collect();
    Ok(Some(Snapshot {
        zone: zone.into(),
        zone_id,
        account: source.id.clone(),
        taken_ms: time,
        dns,
        settings,
        rulesets,
        email,
        destinations,
    }))
}

async fn d1(
    token: &str,
    account: &str,
    db: &str,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Value>> {
    let out = call(
        token,
        Method::Post,
        &format!("/accounts/{account}/d1/database/{db}/query"),
        Some(&json!({"sql": sql, "params": params})),
    )
    .await?;
    Ok(out
        .as_array()
        .and_then(|r| r.first())
        .and_then(|r| r["results"].as_array())
        .cloned()
        .unwrap_or_default())
}

async fn d1_find(token: &str, account: &str, name: &str) -> Result<Option<String>> {
    let rows = call(
        token,
        Method::Get,
        &format!("/accounts/{account}/d1/database?name={name}"),
        None,
    )
    .await?;
    Ok(rows
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["name"] == name)
        .and_then(|d| d["uuid"].as_str())
        .map(str::to_string))
}

async fn table_rows(
    token: &str,
    account: &str,
    db: &str,
    table: &str,
    columns: &[String],
) -> Result<Vec<Value>> {
    let names = columns
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(",");
    let mut rows = Vec::new();
    loop {
        let page = d1(
            token,
            account,
            db,
            &format!(
                "SELECT {names} FROM \"{table}\" ORDER BY rowid LIMIT 500 OFFSET {}",
                rows.len()
            ),
            &[],
        )
        .await?;
        let done = page.len() < 500;
        rows.extend(page);
        if rows.len() > MAX_ROWS {
            return Err(bad("The Data store holds more rows than one copy carries."));
        }
        if done {
            return Ok(rows);
        }
    }
}

async fn columns(token: &str, account: &str, db: &str, table: &str) -> Result<Vec<String>> {
    Ok(d1(
        token,
        account,
        db,
        &format!("PRAGMA table_info(\"{table}\")"),
        &[],
    )
    .await?
    .iter()
    .filter_map(|c| c["name"].as_str().map(str::to_string))
    .collect())
}

fn sha(bytes: &[u8]) -> String {
    pigeon_core::sign::hex(&Sha256::digest(bytes))
}

/// Copy the Data store's D1 from `from` to `to`: tables, rows, then indexes; existing rows are
/// never overwritten; every source row must then be in the destination exactly.
async fn copy_database(
    from: &Account,
    to: &Account,
    source_db: &str,
    target_db: &str,
) -> Result<Value> {
    let (a, b) = (bearer(from)?, bearer(to)?);
    let schema = d1(
        a,
        &from.id,
        source_db,
        "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL \
         AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%' AND name NOT LIKE 'd1_%' \
         ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, name",
        &[],
    )
    .await?;
    let mut tables = Vec::new();
    let mut indexes = Vec::new();
    for row in &schema {
        let name = row["name"].as_str().unwrap_or_default();
        let sql = idempotent_create(row["sql"].as_str().unwrap_or_default())
            .map_err(|why| bad(&format!("{name}: {why}")))?;
        match row["type"].as_str() {
            Some("table") if identifier(name) => tables.push((name.to_string(), sql)),
            Some("index") => indexes.push(sql),
            _ => return Err(bad(&format!("{name} is not something the copy carries."))),
        }
    }
    let mut report = Vec::new();
    for (table, sql) in &tables {
        d1(b, &to.id, target_db, sql, &[]).await?;
        let source_columns = columns(a, &from.id, source_db, table).await?;
        let target_columns = columns(b, &to.id, target_db, table).await?;
        if let Some(missing) = source_columns.iter().find(|c| !target_columns.contains(c)) {
            return Err(bad(&format!(
                "{table}.{missing} is not in the destination's schema."
            )));
        }
        let rows = table_rows(a, &from.id, source_db, table, &source_columns).await?;
        for (sql, params) in insert_batches(table, &source_columns, &rows).map_err(|w| bad(&w))? {
            d1(b, &to.id, target_db, &sql, &params).await?;
        }
        let held = table_rows(b, &to.id, target_db, table, &source_columns).await?;
        let missing = missing_rows(&rows, &held, &source_columns);
        if missing > 0 {
            return Err(bad(&format!(
                "{missing} rows of {table} differ in the destination: an existing row there has the same key. Nothing was overwritten."
            )));
        }
        report.push(json!({"table": table, "rows": rows.len(), "destination_rows": held.len()}));
    }
    for sql in &indexes {
        d1(b, &to.id, target_db, sql, &[]).await?;
    }
    Ok(json!({"tables": report, "indexes": indexes.len()}))
}

/// Copy the Data bucket's objects from `from` to `to` (missing keys only) and verify every
/// source object's bytes in the destination.
async fn copy_bucket(from: &Account, to: &Account, name: &str) -> Result<Value> {
    let bucket = r2::Bucket {
        name: name.into(),
        jurisdiction: None,
    };
    let (a, b) = (bearer(from)?, bearer(to)?);
    let source_bucket = data_bucket_in(from, name).await?;
    let keys = r2::list_with(a, &from.id, &source_bucket, "").await?;
    if keys.len() > MAX_OBJECTS {
        return Err(bad(
            "The Data bucket holds more objects than one copy carries.",
        ));
    }
    let present: BTreeSet<String> = r2::list_with(b, &to.id, &bucket, "")
        .await?
        .into_iter()
        .collect();
    let mut copied = 0;
    let mut bytes = 0usize;
    for key in &keys {
        let body = r2::get_bounded_with(a, &from.id, &source_bucket, key, MAX_OBJECT_BYTES)
            .await?
            .ok_or_else(|| bad(&format!("{key} disappeared from the source.")))?;
        bytes += body.len();
        let digest = sha(&body);
        if !present.contains(key) {
            r2::put_with(b, &to.id, &bucket, key, "application/octet-stream", body).await?;
            copied += 1;
        }
        let held = r2::get_bounded_with(b, &to.id, &bucket, key, MAX_OBJECT_BYTES)
            .await?
            .ok_or_else(|| bad(&format!("{key} is missing in the destination.")))?;
        if sha(&held) != digest {
            return Err(bad(&format!(
                "{key} differs in the destination; nothing was overwritten."
            )));
        }
    }
    Ok(json!({"objects": keys.len(), "copied": copied, "bytes": bytes, "verified": keys.len()}))
}

/// The source Data bucket with its jurisdiction, as the account answers it.
async fn data_bucket_in(account: &Account, name: &str) -> Result<r2::Bucket> {
    for jurisdiction in [None, Some("eu"), Some("fedramp")] {
        let bucket = r2::Bucket {
            name: name.into(),
            jurisdiction: jurisdiction.map(str::to_string),
        };
        if r2::bucket_exists(account, &bucket).await? {
            return Ok(bucket);
        }
    }
    Err(bad("The source Data bucket is not in the source account."))
}

// ---- tools ----

struct Moving {
    moved: Moved,
    record: Instance,
    zone: String,
    source: Account,
    destination: Option<Account>,
    snapshot: Option<Snapshot>,
}

async fn moving(cx: &Context<'_>, host: &str, person: &User, instance: &str) -> Result<Moving> {
    membership::require(cx.env, person, Some(instance), Role::Owner).await?;
    crate::users::require_admin(cx.env, person, "zone move").await?;
    let raw = directory(
        cx.env,
        "setting.get",
        json!({"key": account_move::receipt_key(instance)}),
    )
    .await?;
    let moved: Moved = serde_json::from_str(
        raw.as_str()
            .ok_or_else(|| bad("This instance has not moved to another account."))?,
    )?;
    let record = super::one(cx.env, instance)
        .await?
        .ok_or_else(|| bad("The instance is unknown."))?;
    if tenancy::linked_id(&record) != Some(moved.to.as_str()) {
        return Err(bad("The record no longer names the account it moved to."));
    }
    let zone = record
        .zones
        .first()
        .cloned()
        .ok_or_else(|| bad("The moved instance has no zone to move."))?;
    let source = linked::moved_source_account(cx.env, host, instance, &moved.from).await?;
    let destination = match linked::link(cx.env, instance).await? {
        Some(link) if link.account_id == moved.to => {
            Some(linked::account_for_bound(cx.env, host, instance, &moved.to).await?)
        }
        _ => None,
    };
    let now = worker::js_sys::Date::now() as i64;
    let snapshot = match take_snapshot(&source, &zone, now).await? {
        Some(fresh) => {
            directory(
                cx.env,
                "setting.put",
                json!({"key": snapshot_key(instance), "value": serde_json::to_string(&fresh)?,
                       "ttl_ms": super::KEPT_MS}),
            )
            .await?;
            Some(fresh)
        }
        None => directory(
            cx.env,
            "setting.get",
            json!({"key": snapshot_key(instance)}),
        )
        .await?
        .as_str()
        .map(serde_json::from_str)
        .transpose()?,
    };
    Ok(Moving {
        moved,
        record,
        zone,
        source,
        destination,
        snapshot,
    })
}

fn hostnames(record: &Instance) -> Vec<String> {
    record
        .sites
        .iter()
        .flat_map(|site| &site.targets)
        .filter_map(|target| match target {
            Target::Domain { hostname } => Some(hostname.clone()),
            _ => None,
        })
        .chain(record.redirects.iter().map(|r| r.host.clone()))
        .collect()
}

async fn observe(cx: &Context<'_>, m: &Moving) -> Result<ZoneState> {
    let mut s = ZoneState {
        zone: m.zone.clone(),
        snapshot: m.snapshot.is_some(),
        in_source: zone_row(&m.source, &m.zone).await?.is_some(),
        copied: directory(
            cx.env,
            "setting.get",
            json!({"key": copy_key(&m.record.id)}),
        )
        .await?
        .as_str()
        .map(serde_json::from_str)
        .transpose()?,
        ..ZoneState::default()
    };
    if let Some(group) = tenancy::group(cx.env, &m.moved.to).await?
        && let Some(entry) = group.entry(&m.record.id)
    {
        s.reviewed = entry.reviewed_at(m.record.version)
            || (entry.review.is_some() && entry.record_version == m.record.version);
        s.arriving = entry.arriving.iter().cloned().collect();
    }
    let Some(to) = &m.destination else {
        return Ok(s);
    };
    s.linked = true;
    let token = bearer(to)?;
    let listed = optional(
        token,
        &format!("/accounts/{}/email/routing/addresses", to.id),
    )
    .await;
    if let Some(config) = crate::email::config(&m.record) {
        for wanted in config.destinations() {
            let row = listed.as_array().into_iter().flatten().find(|d| {
                d["email"]
                    .as_str()
                    .is_some_and(|e| e.eq_ignore_ascii_case(&wanted))
            });
            s.destinations
                .push((wanted, row.map(|d| d["verified"].is_string())));
        }
    }
    let bucket = r2::Bucket {
        name: m.moved.bucket.clone(),
        jurisdiction: None,
    };
    s.release = Some(
        r2::get_bounded_with(token, &to.id, &bucket, r2::LIVE, 128)
            .await
            .ok()
            .flatten()
            .is_some_and(|b| String::from_utf8_lossy(&b).trim() == m.moved.live_release),
    );
    let zone = zone_row(to, &m.zone).await?;
    s.destination_status = zone
        .as_ref()
        .and_then(|z| z["status"].as_str().map(str::to_string));
    let Some(zone_id) = zone
        .filter(|z| z["status"] == "active")
        .and_then(|z| z["id"].as_str().map(str::to_string))
    else {
        return Ok(s);
    };
    if let Some(snapshot) = &m.snapshot {
        let wanted = portable(&snapshot.dns, &m.zone, &hostnames(&m.record));
        s.dns = Some(dns_actions(&wanted, &dns_records(token, &zone_id).await?));
    }
    let domains = optional(token, &format!("/accounts/{}/workers/domains", to.id)).await;
    for host in hostnames(&m.record) {
        let on = domains.as_array().into_iter().flatten().any(|d| {
            d["hostname"] == host.as_str() && d["service"].as_str() == m.record.worker.as_deref()
        });
        s.domains.push((host, on));
    }
    let base = format!("/zones/{zone_id}/email/routing");
    let routing = optional(token, &base).await;
    let catch_all = optional(token, &format!("{base}/rules/catch_all")).await;
    let worker = crate::data_store::worker(&m.record);
    s.mail = crate::email::enabled(&m.record).then(|| {
        routing["enabled"] == true
            && catch_all["enabled"] == true
            && catch_all["actions"].as_array().is_some_and(|actions| {
                actions.iter().any(|a| {
                    a["type"] == "worker"
                        && a["value"]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|w| w.as_str() == worker.as_deref()))
                })
            })
    });
    Ok(s)
}

/// What a step's approval pins: the move, the snapshot, and the step's own facts.
async fn facts(cx: &Context<'_>, m: &Moving, step: &str) -> Result<Value> {
    let data = crate::data_store::store_name(&m.record);
    let to = m
        .destination
        .as_ref()
        .ok_or_else(|| bad("Link the moved instance to the destination account first."))?;
    let group = tenancy::group(cx.env, &m.moved.to)
        .await?
        .ok_or_else(|| bad("The destination inventory is missing."))?;
    let entry = group
        .entry(&m.record.id)
        .ok_or_else(|| bad("The moved instance is not a resident of the destination."))?;
    if entry.review.is_none() {
        return Err(bad("Review incumbent changes in the destination first."));
    }
    match step {
        COPY => {
            if !crate::data_store::enabled(&m.record) {
                return Err(bad("The moved instance has no Data store to copy."));
            }
            for kind in [Kind::Bucket, Kind::Database] {
                let resource = Resource {
                    kind,
                    id: data.clone(),
                };
                if !group.resident_owns(&m.record.id, &resource) {
                    return Err(bad(
                        "The destination Data names are not reserved for this instance.",
                    ));
                }
            }
            let source_db = d1_find(bearer(&m.source)?, &m.source.id, &data).await?;
            Ok(json!({"step": COPY, "data": data, "source_db": source_db,
                      "destination_db": d1_find(bearer(to)?, &to.id, &data).await?}))
        }
        RECREATE => {
            let snapshot = m
                .snapshot
                .as_ref()
                .ok_or_else(|| bad("There is no snapshot of the source zone."))?;
            let zone = zone_row(to, &m.zone)
                .await?
                .filter(|z| z["status"] == "active")
                .ok_or_else(|| bad("The zone is not active in the destination yet."))?;
            let zone_id = zone["id"].as_str().unwrap_or_default().to_string();
            if !entry.zones.contains(&zone_id) {
                return Err(bad(
                    "Review incumbent changes again so the arrived zone is recorded.",
                ));
            }
            let wanted = portable(&snapshot.dns, &m.zone, &hostnames(&m.record));
            let actions = dns_actions(&wanted, &dns_records(bearer(to)?, &zone_id).await?);
            Ok(json!({"step": RECREATE, "zone_id": zone_id, "actions": actions}))
        }
        _ => Err(bad("Choose step `copy` or `recreate`.")),
    }
}

/// The digest a step's approval binds: the move, the step's facts and, for `recreate`, the
/// snapshot it recreates from (kept once the zone has left the source, so stable until apply).
fn step_digest(m: &Moving, facts: &Value) -> Result<String> {
    let snapshot = match (facts["step"].as_str(), &m.snapshot) {
        (Some(RECREATE), Some(s)) => Some(hash(&serde_json::to_string(s)?)),
        _ => None,
    };
    Ok(hash(&serde_json::to_string(&(
        INTENT, &m.moved, snapshot, facts,
    ))?))
}

fn caller_person<'a>(cx: &'a Context<'_>) -> Result<(&'a crate::users::Caller, &'a User)> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("A known caller is required."))?;
    let person = person_of(caller).ok_or_else(|| bad("The caller needs an approving person."))?;
    Ok((caller, person))
}

pub async fn plan(cx: &Context<'_>, host: &str, args: &Value) -> Result<Value> {
    let (caller, person) = caller_person(cx)?;
    let instance = crate::arg(args, "instance")?;
    let m = moving(cx, host, person, instance).await?;
    let state = observe(cx, &m).await?;
    let mut out = json!({
        "instance": instance,
        "zone": m.zone,
        "from_account": m.moved.from,
        "to_account": m.moved.to,
        "snapshot": m.snapshot.as_ref().map(|s| json!({
            "taken_ms": s.taken_ms, "records": s.dns.len(),
            "portable": portable(&s.dns, &m.zone, &hostnames(&m.record)).len(),
            "settings": s.settings, "rulesets": s.rulesets, "email": s.email,
            "destinations": s.destinations,
        })),
        "checklist": checklist(&state),
        "downtime": "The site and mail stop answering from the source when Cloudflare moves the zone; they answer again from the destination once instance_apply attaches the custom domains and turns Email Routing on there. Approve that plan right after the zone turns active: expect minutes, plus DNS caches of up to the old records' TTL. Senders retry mail meanwhile.",
    });
    let Some(step) = args["step"].as_str() else {
        return Ok(out);
    };
    let facts = facts(cx, &m, step).await?;
    out["step"] = facts.clone();
    if args["propose"] != true {
        return Ok(out);
    }
    let created = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": pigeon_core::approval_grant::ACCOUNT_MOVE_KIND,
            "subject": instance,
            "digest": step_digest(&m, &facts)?,
            "summary": {"instance": instance, "zone": m.zone, "to_account": m.moved.to, "step": facts},
            "payload": {"intent": INTENT, "instance": instance, "step": step},
            "caller_id": caller.user.id,
            "approver_id": person.id,
            "pending_ms": PENDING_MS,
        }),
    )
    .await?;
    out["approval"] = created["record"]["id"].clone();
    Ok(out)
}

pub async fn apply(cx: &Context<'_>, host: &str, args: &Value) -> Result<Value> {
    let (caller, person) = caller_person(cx)?;
    let approval = crate::arg(args, "plan")?;
    let row = directory(cx.env, "approval.get", json!({"id": approval})).await?;
    if row["kind"] != pigeon_core::approval_grant::ACCOUNT_MOVE_KIND
        || row["payload"]["intent"] != INTENT
    {
        return Err(bad("Use an approved zone move step."));
    }
    let instance = row["payload"]["instance"].as_str().unwrap_or_default();
    let step = row["payload"]["step"].as_str().unwrap_or_default();
    let m = moving(cx, host, person, instance).await?;
    let facts = facts(cx, &m, step).await?;
    super::take(cx, approval, &step_digest(&m, &facts)?, &caller.user.id).await?;
    let to = m
        .destination
        .as_ref()
        .ok_or_else(|| bad("The destination link closed."))?;
    let data = crate::data_store::store_name(&m.record);
    let token = pigeon_core::webauthn::random()?;
    let resources = if step == COPY {
        json!([{"kind":"bucket","id":data},{"kind":"database","id":data}])
    } else {
        json!([])
    };
    tenancy::success(
        directory(
            cx.env,
            "cf.tenancy.resident_write",
            json!({"account": m.moved.to, "instance": instance, "token": token, "resources": resources}),
        )
        .await?,
    )?;
    let outcome = async {
        if step == COPY {
            run_copy(cx, &m, to, &data, &token).await
        } else {
            run_recreate(cx, &m, to, &facts).await
        }
    }
    .await;
    let finish = directory(
        cx.env,
        "cf.tenancy.finish",
        json!({"account": m.moved.to, "token": token}),
    )
    .await
    .and_then(tenancy::success);
    outcome.and_then(|done| finish.map(|()| done))
}

async fn record_created(
    cx: &Context<'_>,
    m: &Moving,
    token: &str,
    kind: &str,
    name: &str,
) -> Result<()> {
    tenancy::success(
        directory(
            cx.env,
            "ledger.zone_move_record",
            json!({"account": m.moved.to, "instance": m.record.id, "token": token, "kind": kind, "name": name}),
        )
        .await?,
    )
}

async fn run_copy(
    cx: &Context<'_>,
    m: &Moving,
    to: &Account,
    data: &str,
    token: &str,
) -> Result<Value> {
    let bucket = r2::Bucket {
        name: data.into(),
        jurisdiction: None,
    };
    if r2::ensure_bucket_with(bearer(to)?, &to.id, &bucket)
        .await?
        .created
    {
        record_created(cx, m, token, "bucket", data).await?;
    }
    r2::require_private_bucket(to, &bucket).await?;
    let target_db = match d1_find(bearer(to)?, &to.id, data).await? {
        Some(id) => id,
        None => {
            let made = call(
                bearer(to)?,
                Method::Post,
                &format!("/accounts/{}/d1/database", to.id),
                Some(&json!({"name": data})),
            )
            .await?;
            record_created(cx, m, token, "database", data).await?;
            made["uuid"]
                .as_str()
                .ok_or_else(|| bad("Cloudflare did not answer the new D1 database's id."))?
                .to_string()
        }
    };
    let source_db = d1_find(bearer(&m.source)?, &m.source.id, data)
        .await?
        .ok_or_else(|| bad("The source D1 database is not in the source account."))?;
    let objects = copy_bucket(&m.source, to, data).await?;
    let rows = copy_database(&m.source, to, &source_db, &target_db).await?;
    // The forward destinations, added now so the owner can verify them before the cutover.
    let mut added = Vec::new();
    if let Some(config) = crate::email::config(&m.record) {
        let listed = optional(
            bearer(to)?,
            &format!("/accounts/{}/email/routing/addresses", to.id),
        )
        .await;
        for email in config.destinations() {
            let known = listed.as_array().into_iter().flatten().any(|d| {
                d["email"]
                    .as_str()
                    .is_some_and(|e| e.eq_ignore_ascii_case(&email))
            });
            if !known {
                call(
                    bearer(to)?,
                    Method::Post,
                    &format!("/accounts/{}/email/routing/addresses", to.id),
                    Some(&json!({"email": email})),
                )
                .await?;
                added.push(email);
            }
        }
    }
    let receipt = json!({
        "copied_ms": worker::js_sys::Date::now() as i64,
        "objects": objects, "database": rows, "destinations_added": added.len(),
    });
    directory(
        cx.env,
        "setting.put",
        json!({"key": copy_key(&m.record.id), "value": receipt.to_string(), "ttl_ms": super::KEPT_MS}),
    )
    .await?;
    Ok(
        json!({"copied": receipt, "next": "Verify each forward destination from the email Cloudflare sent, then move the Registrar domain."}),
    )
}

async fn run_recreate(cx: &Context<'_>, m: &Moving, to: &Account, facts: &Value) -> Result<Value> {
    let zone_id = facts["zone_id"].as_str().unwrap_or_default();
    let actions: DnsActions = DnsActions {
        create: serde_json::from_value(facts["actions"]["create"].clone())?,
        present: facts["actions"]["present"].as_u64().unwrap_or(0) as usize,
        conflicts: serde_json::from_value(facts["actions"]["conflicts"].clone())?,
    };
    for record in &actions.create {
        let mut body = json!({"type": record.kind, "name": record.name, "content": record.content, "ttl": record.ttl});
        if let Some(proxied) = record.proxied {
            body["proxied"] = json!(proxied);
        }
        if let Some(priority) = record.priority {
            body["priority"] = json!(priority);
        }
        call(
            bearer(to)?,
            Method::Post,
            &format!("/zones/{zone_id}/dns_records"),
            Some(&body),
        )
        .await?;
    }
    let receipt = json!({
        "recreated_ms": worker::js_sys::Date::now() as i64, "zone_id": zone_id,
        "created": actions.create.len(), "present": actions.present, "left_for_owner": actions.conflicts,
    });
    directory(
        cx.env,
        "setting.put",
        json!({"key": recreate_key(&m.record.id), "value": receipt.to_string(), "ttl_ms": super::KEPT_MS}),
    )
    .await?;
    Ok(
        json!({"recreated": receipt, "next": "Plan and apply the instance (instance_plan) to attach its custom domains and turn Email Routing on."}),
    )
}
