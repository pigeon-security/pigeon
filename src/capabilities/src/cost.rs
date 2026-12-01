//! `cost_daily`: read-only daily cost buckets for the iOS app's Cost screen and the console's
//! timeline. It joins Cloudflare's billable usage, the AI Gateway's cost per model family and run
//! (`models_daily`), the AI agent runs' roles, and each space's run estimates (`jobs_list`), and
//! splits the cost into the timeline's groups ([`group_of`]). Closed days are kept in the
//! Directory's settings, one key per month, kept for good ([`KEPT_MS`]), so the `31d` and `all`
//! ranges reach back past the gateway's 31-day window. They are written once a UTC day by the
//! platform's scheduled handler ([`daily_due`], [`store_daily`]), not on reads: reads only read
//! them. Until then nothing was kept, because the months were written without a lifetime and the
//! Directory's default (a day) expired each of them. A closed day's gateway logs do not
//! change once its UTC day has ended, so a stored day that holds the gateway's reading
//! ([`gateway_settled`]) is not listed again: a read lists the gateway's logs only from the oldest
//! day of its range that is not stored yet ([`live_window`]), usually today alone. Listing every
//! gateway's logs for 7 days took longer than the console's 10-second read limit. The folding is
//! pure; only [`cost_daily`] reads or writes anything.

use std::collections::{BTreeMap, BTreeSet};

use pigeon_models::daily::{day_of, days_ending};
use pigeon_models::platform_gateways::{Declaration, GATEWAYS};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use worker::js_sys::Date;
use worker::{Error, Method, Result};

use crate::observability::{BILLING_PERMISSION, with_token, within};
use crate::{Context, dispatch};

/// The Cloudflare lines that are always answered, in order. `Other` follows when it cost something.
const LINES: [&str; 5] = ["CI Containers", "Workers", "Workers AI", "D1", "R2"];
/// The line name that stands for Cloudflare AI Gateway billing rows. They never reach the answer's
/// Cloudflare lines: the gateway's logs already count the same spend.
const AI_GATEWAY_LINE: &str = "AI Gateway";
/// The gateway provider name of Workers AI calls, as `models_daily` keys `by_provider`.
const WORKERS_AI: &str = "workers-ai";
/// The estimated purchase fee on credits usage, as a share of that usage.
const CREDITS_FEE: f64 = 0.05;
/// The model families that are always answered, in order. `Other` follows when it cost something.
const MODELS: [&str; 4] = ["Opus", "Sonnet", "Haiku", "OpenAI"];
/// The roles that are always answered, in order. `other` follows when it cost something.
const ROLES: [&str; 2] = ["planner", "executor"];
/// The most days one answer spans, so a bad stored day cannot make the answer huge.
const SPAN_CAP: usize = 4_000;
/// The key of the sorted list of months that have a stored rollup.
const INDEX_KEY: &str = "cost.daily.months";
/// The day record key that says the gateway's logs were read for that day, also when they held
/// no cost.
pub const GATEWAY_READ: &str = "gateway_read";
/// The day record key of each space's run estimates on that day: `{instance: usd}`.
pub const RUNS: &str = "runs";
/// How long a stored month (and the index, and the daily marker) is kept: for good, as
/// `apple.rs` keeps what pigeon made. Without it the Directory's one-day default expires them.
pub const KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;
/// The settings key of the daily store's marker: `{tried, stored}`, the UTC days it last ran
/// and last succeeded.
pub const DAILY_KEY: &str = "cost.daily.stored";
/// The days the first daily store covers, and the most any covers.
pub const BACKFILL_DAYS: usize = 31;
/// The days of run estimates each daily store reads again, so a run that ended late is counted.
pub const RUN_DAYS: usize = 7;

/// The timeline's cost groups, in order.
pub const GROUPS: [&str; 3] = ["sites", "data", "platform"];

/// The timeline group a Cloudflare line's cost goes to: Workers and R2, which serve the sites,
/// to `sites`; CI Containers, Workers AI, D1 and the other platform lines to `platform`.
/// Billing does not split Workers or R2 by script or bucket, so all of each goes to `sites`.
/// Model cost (the gateway) is `platform`, and run estimates are `data`. Pure.
pub fn group_of(line: &str) -> &'static str {
    match line {
        "Workers" | "R2" => "sites",
        _ => "platform",
    }
}

/// The Directory `setting.put` arguments that keep `value` at `key` for [`KEPT_MS`]. Pure.
pub fn put_args(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": value, "ttl_ms": KEPT_MS })
}

/// The settings key of a month's rollup, such as `cost.daily.2026-03`.
fn month_key(month: &str) -> String {
    format!("cost.daily.{month}")
}

/// `x` rounded to a millionth.
fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// A number that may be sent as a JSON number or a string; 0 for anything else.
fn num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

/// The answer's Cloudflare line for a billing `ServiceName`.
pub fn line_of(service: &str) -> &'static str {
    if service.contains("AI Gateway") {
        AI_GATEWAY_LINE
    } else if service.contains("Container") {
        "CI Containers"
    } else if service.contains("Workers AI") {
        "Workers AI"
    } else if service.contains("Workers") {
        "Workers"
    } else if service.contains("D1") {
        "D1"
    } else if service.contains("R2") {
        "R2"
    } else {
        "Other"
    }
}

/// Billing rows folded into days: each day's `{"cloudflare": {line: usd}, "granularity":
/// {line: "day"|"period"}, "ai_gateway_billing": usd}`. The last is the AI Gateway rows, which
/// are left out of the lines.
#[derive(Debug, Default, PartialEq)]
pub struct Billing {
    /// The days that have any cost row, up to today.
    pub days: BTreeMap<String, Value>,
}

/// The rows of a billable usage answer: a list, a list under `data`, `rows` or `result`, or one
/// row on its own.
fn billing_rows(result: &Value) -> Vec<Value> {
    for v in [result, &result["data"], &result["rows"], &result["result"]] {
        if let Some(a) = v.as_array() {
            return a.clone();
        }
    }
    if result["ServiceName"].is_string() {
        return vec![result.clone()];
    }
    Vec::new()
}

/// Per-source status for the answer: adds `status` (`ok`, `empty` or `unavailable`) and, when
/// not `ok`, `why` (a short sentence) to `cloudflare` and `ai_gateway`. `cf_why` and `ai_why` are
/// the reasons a source failed, none when it answered. Pure.
pub fn with_status(answer: &mut Value, cf_why: Option<&str>, ai_why: Option<&str>) {
    for (key, why) in [("cloudflare", cf_why), ("ai_gateway", ai_why)] {
        let empty = num(&answer[key]["total"]) == 0.0;
        let (status, text) = match (why, empty) {
            (Some(w), _) => ("unavailable", Some(w.to_string())),
            (None, true) => (
                "empty",
                Some("the source answered with no cost for this range".to_string()),
            ),
            (None, false) => ("ok", None),
        };
        answer[key]["status"] = json!(status);
        if let Some(t) = text {
            answer[key]["why"] = json!(t);
        }
    }
}

/// Billable usage rows folded into days up to `today`. Only `ServiceName`, `BilledCost` and the
/// charge period are read, so the billing account's name and id never get this far. A row of one
/// UTC day goes on that day; a longer one is spread evenly over its days up to today and marked
/// `period`. A row with no readable start is skipped.
pub fn billing_days(result: &Value, today: &str) -> Billing {
    let rows = billing_rows(result);
    type Cell = (f64, bool);
    let mut by: BTreeMap<String, BTreeMap<&'static str, Cell>> = BTreeMap::new();
    for row in &rows {
        let Some(name) = row["ServiceName"].as_str() else {
            continue;
        };
        let usd = num(&row["BilledCost"]);
        // The charge period, else the billing period (both are FOCUS columns).
        let pick = |a: &str, b: &str| {
            row[a]
                .as_str()
                .filter(|s| day_of(s).is_some())
                .or_else(|| row[b].as_str())
        };
        let Some(start) = pick("ChargePeriodStart", "BillingPeriodStart").and_then(day_of) else {
            continue;
        };
        let end = pick("ChargePeriodEnd", "BillingPeriodEnd");
        let end_day = end.and_then(day_of).unwrap_or(start);
        // An end at midnight (or a bare date) is exclusive: the period stops the day before.
        let at_midnight = end.is_some_and(|e| {
            e.len() == 10 || e.get(11..).is_some_and(|t| t.starts_with("00:00:00"))
        });
        let last = if end_day > start && at_midnight {
            days_ending(end_day, 2).into_iter().next()
        } else {
            None
        }
        .unwrap_or_else(|| end_day.to_string());
        let last = if last.as_str() < start {
            start.to_string()
        } else {
            last
        };
        let span: Vec<String> = days_ending(&last, SPAN_CAP)
            .into_iter()
            .filter(|d| d.as_str() >= start)
            .collect();
        let period = span.len() > 1;
        let covered: Vec<&String> = span.iter().filter(|d| d.as_str() <= today).collect();
        if covered.is_empty() {
            continue;
        }
        let share = usd / covered.len() as f64;
        for day in covered {
            let cell = by
                .entry(day.clone())
                .or_default()
                .entry(line_of(name))
                .or_insert((0.0, false));
            cell.0 += share;
            cell.1 |= period;
        }
    }
    let days = by
        .into_iter()
        .map(|(day, lines)| {
            let mut cloudflare = Map::new();
            let mut granularity = Map::new();
            let mut gateway_usd = 0.0;
            for (line, (usd, period)) in lines {
                if line == AI_GATEWAY_LINE {
                    gateway_usd += usd;
                    continue;
                }
                cloudflare.insert(line.to_string(), json!(round6(usd)));
                let g = if period { "period" } else { "day" };
                granularity.insert(line.to_string(), json!(g));
            }
            (
                day,
                json!({
                    "cloudflare": cloudflare,
                    "granularity": granularity,
                    "ai_gateway_billing": round6(gateway_usd),
                }),
            )
        })
        .collect();
    Billing { days }
}

/// A run id's role from `ai_agents_status`' list (`{runs: [{run, role}]}`): planner or executor.
pub fn roles_of(agents: &Value) -> BTreeMap<String, String> {
    agents["runs"]
        .as_array()
        .map(|runs| {
            runs.iter()
                .filter_map(|r| {
                    Some((
                        r["run"].as_str()?.to_string(),
                        r["role"].as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The live per-day records: Cloudflare cost from `billing`, and the gateway's cost per family
/// and per role from `models` (the `models_daily` answer) joined with `roles`. A source that is
/// `None` leaves its keys out of every record, so it never overwrites a stored value. A run not
/// in `roles`, and cost with no run, is role `other`.
pub fn live_days(
    billing: Option<&Billing>,
    models: Option<&Value>,
    roles: Option<&BTreeMap<String, String>>,
    anthropic: Option<&Value>,
) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(b) = billing {
        for (day, rec) in &b.days {
            out.insert(day.clone(), merge_day(&Value::Null, rec, false));
        }
    }
    if let Some(models) = models {
        gateway_days(&mut out, models, roles);
    }
    // Anthropic's own figures, on the days it has them.
    for (day, d) in anthropic
        .and_then(|a| a["by_day"].as_object())
        .into_iter()
        .flatten()
    {
        let by_model: Map<String, Value> = d["by_model"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(m, e)| (m.clone(), json!(num(&e["cost_usd"]))))
            .collect();
        let rec = json!({ "anthropic": {
            "cost_usd": num(&d["cost_usd"]),
            "tokens": d["tokens"],
            "by_model": by_model,
        }});
        let old = out.get(day).cloned().unwrap_or(Value::Null);
        out.insert(day.clone(), merge_day(&old, &rec, false));
    }
    out
}

/// Lays the gateway's per-day records from `models` (the `models_daily` answer) over `out`.
fn gateway_days(
    out: &mut BTreeMap<String, Value>,
    models: &Value,
    roles: Option<&BTreeMap<String, String>>,
) {
    let days: Vec<String> = models["days"]
        .as_array()
        .map(|d| {
            d.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    for day in days {
        let mut rec = Map::new();
        rec.insert(GATEWAY_READ.into(), json!(true));
        let gateway_details = gateway_details_for_day(models, &day);
        if !gateway_details.is_empty() {
            rec.insert("gateway_details".into(), Value::Object(gateway_details));
        }
        let mut families = Map::new();
        for (name, by_day) in models["by_family"].as_object().into_iter().flatten() {
            let usd = num(&by_day[&day]);
            if usd != 0.0 {
                families.insert(name.clone(), json!(usd));
            }
        }
        let mut by_role: BTreeMap<&str, f64> = BTreeMap::new();
        if let Some(roles) = roles {
            for (run, by_day) in models["by_run"].as_object().into_iter().flatten() {
                let role = match roles.get(run).map(String::as_str) {
                    Some("planner") => "planner",
                    Some("executor") => "executor",
                    _ => "other",
                };
                *by_role.entry(role).or_default() += num(&by_day[&day]);
            }
            *by_role.entry("other").or_default() += num(&models["unattributed"][&day]);
        }
        // A day with no cost in the listing says nothing: the gateway's logs may be shorter
        // than what is stored, so an empty day never replaces a stored one.
        if families.is_empty() && by_role.values().all(|v| *v == 0.0) {
            let old = out.get(&day).cloned().unwrap_or(Value::Null);
            out.insert(day, merge_day(&old, &Value::Object(rec), false));
            continue;
        }
        rec.insert("models".into(), Value::Object(families));
        let mut providers = Map::new();
        for (name, by_day) in models["by_provider"].as_object().into_iter().flatten() {
            let usd = num(&by_day[&day]);
            if usd != 0.0 {
                providers.insert(name.clone(), json!(usd));
            }
        }
        rec.insert("gateway_providers".into(), Value::Object(providers));
        // The route split. A gateway without `by_route` leaves it out, which reads as all BYOK.
        if models["by_route"].is_object() {
            let route = |name: &str| round6(num(&models["by_route"][name][&day]));
            rec.insert(
                "gateway_routes".into(),
                json!({ "byok": route("byok"), "credits": route("credits") }),
            );
        }
        let mut anth = Map::new();
        for (model, by_day) in models["by_provider_model"]["anthropic"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let d = &by_day[&day];
            if d.is_object() {
                anth.insert(
                    model.clone(),
                    json!({
                        "cost_usd": num(&d["cost_usd"]),
                        "tokens_in": num(&d["tokens_in"]),
                        "tokens_out": num(&d["tokens_out"]),
                    }),
                );
            }
        }
        rec.insert("gateway_anthropic".into(), Value::Object(anth));
        if roles.is_some() {
            let r: Map<String, Value> = by_role
                .into_iter()
                .filter(|(_, v)| *v != 0.0)
                .map(|(k, v)| (k.to_string(), json!(round6(v))))
                .collect();
            rec.insert("roles".into(), Value::Object(r));
        }
        let old = out.get(&day).cloned().unwrap_or(Value::Null);
        out.insert(day, merge_day(&old, &Value::Object(rec), false));
    }
}

/// Extracts one day's gateway snapshots. No costs for a gateway/day says nothing about history,
/// just as for the existing family totals.
fn gateway_details_for_day(models: &Value, day: &str) -> Map<String, Value> {
    let mut details = Map::new();
    for (id, gateway) in models["by_gateway"].as_object().into_iter().flatten() {
        let total = num(&gateway["by_day"][day]);
        let mut providers = Map::new();
        for (provider, model_days) in gateway["by_provider_model"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let costs: Map<String, Value> = model_days
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, days)| {
                    let usd = num(&days[day]);
                    (usd != 0.0).then(|| (name.clone(), json!(usd)))
                })
                .collect();
            if !costs.is_empty() {
                providers.insert(provider.clone(), Value::Object(costs));
            }
        }
        if total != 0.0 || !providers.is_empty() {
            let truncated = models["gateways"][id]["truncated"]
                .as_bool()
                .unwrap_or(models["truncated"] == true);
            details.insert(
                id.clone(),
                json!({ "total": total, "models": providers, "truncated": truncated }),
            );
        }
    }
    details
}

/// A stored or live day `old` with the keys of `new` laid over it. The legacy gateway keys of
/// `old` stay when the listing was truncated. Gateway snapshots merge independently; the
/// other sources keep their existing merge rules.
pub fn merge_day(old: &Value, new: &Value, truncated: bool) -> Value {
    let mut out = old.as_object().cloned().unwrap_or_default();
    for (key, value) in new.as_object().into_iter().flatten() {
        // Run estimates merge by space: a space whose runs were not read keeps its figure.
        if key == RUNS {
            if let Some(fresh) = value.as_object() {
                let mut runs = out
                    .get(key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                runs.extend(fresh.iter().map(|(k, v)| (k.clone(), v.clone())));
                out.insert(key.clone(), Value::Object(runs));
            }
            continue;
        }
        if key == "gateway_details" {
            if let Some(fresh) = value.as_object() {
                let mut details = out
                    .get(key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (id, snapshot) in fresh {
                    if snapshot.is_object()
                        && !(snapshot["truncated"].as_bool().unwrap_or(truncated)
                            && details.contains_key(id))
                    {
                        details.insert(id.clone(), snapshot.clone());
                    }
                }
                out.insert(key.clone(), Value::Object(details));
            }
            continue;
        }
        let gateway = matches!(
            key.as_str(),
            "models" | "roles" | "gateway_providers" | "gateway_anthropic" | "gateway_routes"
        );
        if gateway && truncated && out.contains_key(key) {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

/// A stored month (`{day: record}`, or null for none) with the `fresh` days laid over it by
/// [`merge_day`]. Days of the month that `fresh` lacks stay as they were.
pub fn merge_month(existing: &Value, fresh: &BTreeMap<String, Value>, truncated: bool) -> Value {
    let mut out = existing.as_object().cloned().unwrap_or_default();
    for (day, rec) in fresh {
        let merged = merge_day(
            &out.get(day).cloned().unwrap_or(Value::Null),
            rec,
            truncated,
        );
        out.insert(day.clone(), merged);
    }
    Value::Object(out)
}

/// The closed days (before `today`) of `live`, grouped by their `YYYY-MM` month: what to store.
pub fn closed_by_month(
    live: &BTreeMap<String, Value>,
    today: &str,
) -> BTreeMap<String, BTreeMap<String, Value>> {
    let mut months: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for (day, rec) in live {
        if day.as_str() < today && day_of(day).is_some() {
            months
                .entry(day[..7].to_string())
                .or_default()
                .insert(day.clone(), rec.clone());
        }
    }
    months
}

/// Whether a stored day already holds the gateway's reading of it: marked [`GATEWAY_READ`], or,
/// for a day stored before the mark, with gateway cost in it. Only closed days are stored, and a
/// closed day's logs do not change, so such a day need not be listed again.
pub fn gateway_settled(rec: &Value) -> bool {
    rec[GATEWAY_READ] == true || rec.get("models").is_some() || rec.get("gateway_details").is_some()
}

/// How many days ending `today` the gateway's logs must be listed for, of the `window` days a
/// range covers: today, and back to the oldest closed day that no `stored` month settles
/// ([`gateway_settled`]). 1 when every closed day is settled. Pure.
pub fn live_window(today: &str, window: usize, stored: &BTreeMap<String, Value>) -> usize {
    let days = days_ending(today, window.max(1));
    let settled = |day: &str| {
        stored
            .get(day.get(..7).unwrap_or_default())
            .is_some_and(|m| gateway_settled(&m[day]))
    };
    days.iter()
        .position(|d| d.as_str() < today && !settled(d))
        .map_or(1, |i| days.len() - i)
}

/// Whether a stored day among `days` was read from a cut-short gateway listing: one of its
/// gateway snapshots says `truncated`. Pure.
pub fn stored_truncated(days: &[String], stored: &BTreeMap<String, Value>) -> bool {
    days.iter().any(|day| {
        let rec = stored
            .get(day.get(..7).unwrap_or_default())
            .map_or(&Value::Null, |m| &m[day.as_str()]);
        rec["gateway_details"]
            .as_object()
            .is_some_and(|g| g.values().any(|s| s["truncated"] == true))
    })
}

/// The stored months a read of `range` needs, of the `index`: all of them for `all`; else the
/// first (for `stored_from`), and those of the `window` days ending `today`. Pure.
pub fn wanted_months(range: &str, index: &[String], today: &str, window: usize) -> Vec<String> {
    if range == "all" {
        return index.to_vec();
    }
    let mut w: BTreeSet<String> = index.first().cloned().into_iter().collect();
    for d in days_ending(today, window)
        .iter()
        .map(String::as_str)
        .chain([today])
    {
        let month = d.get(..7).unwrap_or_default().to_string();
        if index.contains(&month) {
            w.insert(month);
        }
    }
    w.into_iter().collect()
}

/// A name as one of `known`, or `other` when it is none of them.
fn bucket(name: &str, known: &[&str], other: &str) -> String {
    if known.contains(&name) {
        name.to_string()
    } else {
        other.to_string()
    }
}

/// The cost of each bucket of `group` on each of `days`, from the merged day records.
fn series(
    days: &[String],
    merged: &BTreeMap<String, Value>,
    group: &str,
    known: &[&str],
    other: &str,
) -> BTreeMap<String, BTreeMap<String, f64>> {
    let mut out: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    for day in days {
        for (name, usd) in merged
            .get(day)
            .and_then(|r| r[group].as_object())
            .into_iter()
            .flatten()
        {
            *out.entry(bucket(name, known, other))
                .or_default()
                .entry(day.clone())
                .or_default() += num(usd);
        }
    }
    out
}

/// One answer entry: `name`, its total and its non-zero days, all rounded to a millionth.
fn entry(name: &str, by_day: Option<&BTreeMap<String, f64>>) -> (Value, f64) {
    let days: BTreeMap<String, f64> = by_day
        .into_iter()
        .flatten()
        .map(|(d, v)| (d.clone(), round6(*v)))
        .filter(|(_, v)| *v != 0.0)
        .collect();
    let total = round6(days.values().sum());
    (
        json!({ "name": name, "total": total, "by_day": days }),
        total,
    )
}

/// The entries for `fixed` names (always) and `other` (only when above 0), and their sum.
fn entries(
    fixed: &[&str],
    other: &str,
    data: &BTreeMap<String, BTreeMap<String, f64>>,
) -> (Vec<Value>, f64) {
    let mut out = Vec::new();
    let mut sum = 0.0;
    for name in fixed {
        let (e, t) = entry(name, data.get(*name));
        out.push(e);
        sum += t;
    }
    let (e, t) = entry(other, data.get(other));
    if t > 0.0 {
        out.push(e);
        sum += t;
    }
    (out, round6(sum))
}

/// Counts Workers AI once. Workers AI calls go through the credits gateway, so the gateway's
/// logs carry their cost, and they are counted there, in the credits route. Cloudflare billing
/// may show the same calls on its "Workers AI" line. For each day the line becomes
/// `max(0, billing Workers AI - gateway workers-ai log cost)`: the part of the billing the logs
/// already count is taken off. Pigeon has no other Workers AI use, so what is left is spend the
/// logs do not show. Returns the amount taken off, over all `days` and rounded to a millionth; the
/// answer gives it as `credits.workers_ai_billing_usd`, so a person can check it. The total
/// follows from the reduced line. AI Gateway billing rows stay out of the total (see
/// [`AI_GATEWAY_LINE`]).
fn take_gateway_workers_ai(
    cloudflare: &mut BTreeMap<String, BTreeMap<String, f64>>,
    days: &[String],
    merged: &BTreeMap<String, Value>,
) -> f64 {
    let mut taken = 0.0;
    let Some(line) = cloudflare.get_mut("Workers AI") else {
        return 0.0;
    };
    for day in days {
        let Some(billed) = line.get_mut(day) else {
            continue;
        };
        let logged = merged
            .get(day)
            .map_or(0.0, |r| num(&r["gateway_providers"][WORKERS_AI]));
        let kept = (*billed - logged).max(0.0);
        taken += *billed - kept;
        *billed = kept;
    }
    round6(taken)
}

type DayCosts = BTreeMap<String, f64>;

/// Raw log totals, and model series scoped to the gateway that served them.
fn gateway_entry(g: &Declaration, days: &[String], merged: &BTreeMap<String, Value>) -> Value {
    let mut totals = DayCosts::new();
    let mut models: BTreeMap<(&str, &str), DayCosts> = BTreeMap::new();
    for day in days {
        let Some(rec) = merged.get(day) else { continue };
        let gateway = &rec["gateway_details"][g.id];
        totals.insert(day.clone(), num(&gateway["total"]));
        for (provider, costs) in gateway["models"].as_object().into_iter().flatten() {
            for (name, cost) in costs.as_object().into_iter().flatten() {
                models
                    .entry((provider, name))
                    .or_default()
                    .insert(day.clone(), num(cost));
            }
        }
    }
    let by_model: Vec<_> = models
        .iter()
        .map(|(&(provider, name), costs)| {
            let mut model = entry(name, Some(costs)).0;
            model["provider"] = json!(provider);
            model
        })
        .collect();
    let (gateway, total) = entry(g.label, Some(&totals));
    json!({
        "id": g.id,
        "billing": g.billing(),
        "provider": g.provider,
        "label": g.label,
        "total": total,
        "by_day": gateway["by_day"],
        "by_model": by_model,
    })
}

const PROMOTIONAL_GRANTS: &str = include_str!("promotional-grants.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantConfig {
    grants: Vec<Grant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    name: String,
    amount_cents: u64,
    expiry: String,
    applications: Vec<Application>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Application {
    day: String,
    amount_cents: u64,
}

/// Adds the public promotional ledger and net cost to an assembled response. The ledger
/// counts only recorded applications, not the grant face value or any billing rows.
pub fn apply_promotional_grants(answer: &mut Value, config: &str) {
    let days: BTreeSet<&str> = answer["days"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let gross = num(&answer["total"]);
    let (grants, period_cents) = match promotional_summary(config, &days) {
        Some(summary) => summary,
        None => {
            if let Some(notes) = answer["notes"].as_array_mut() {
                notes.push(json!(
                    "The promotional grant configuration is invalid; no discount was applied."
                ));
            }
            (Vec::new(), 0)
        }
    };
    answer["credits"]["grants"] = json!(grants);
    answer["net_total"] = json!(round6(gross - usd(period_cents)));
}

fn usd(cents: u64) -> f64 {
    cents as f64 / 100.0
}

fn promotional_summary(config: &str, days: &BTreeSet<&str>) -> Option<(Vec<Value>, u64)> {
    let config: GrantConfig = toml::from_str(config).ok()?;
    let valid_day = |day: &str| day_of(day) == Some(day) && days_ending(day, 1) == [day];
    let today = days.last().copied().unwrap_or_default();
    let mut period = 0_u64;
    let mut grants = Vec::new();
    for grant in config.grants {
        if grant.name.trim().is_empty() || !valid_day(&grant.expiry) {
            return None;
        }
        let mut used = 0_u64;
        let mut lifetime = 0_u64;
        for app in grant.applications {
            if !valid_day(&app.day) || app.day > grant.expiry {
                return None;
            }
            lifetime = lifetime.checked_add(app.amount_cents)?;
            if app.day.as_str() <= today {
                used = used.checked_add(app.amount_cents)?;
            }
            if days.contains(app.day.as_str()) {
                period = period.checked_add(app.amount_cents)?;
            }
        }
        if lifetime > grant.amount_cents {
            return None;
        }
        grants.push(json!({
            "name": grant.name,
            "amount": usd(grant.amount_cents),
            "used": usd(used),
            "remaining": if grant.expiry.as_str() < today { 0.0 } else { usd(grant.amount_cents - used) },
            "expiry": grant.expiry,
        }));
    }
    Some((grants, period))
}

/// The answer for `range` (`today`, `7d`, `31d` or `all`; anything else is `7d`) on `today`: the
/// `stored` months (month to `{day: record}`) with the `live` days laid over them, the live
/// ones winning (see [`merge_day`] for a `truncated` listing). `groups` splits the cost by the
/// timeline's groups ([`group_of`]): `sites` and `platform` add up to `total`; `data` (the
/// spaces' run estimates) is on top of it. Pure.
#[allow(clippy::too_many_arguments)]
pub fn assemble(
    range: &str,
    today: &str,
    stored: &BTreeMap<String, Value>,
    live: &BTreeMap<String, Value>,
    truncated: bool,
    anthropic_unavailable: bool,
    mut notes: Vec<String>,
    unavailable: Vec<Value>,
) -> Value {
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    for month in stored.values() {
        for (day, rec) in month.as_object().into_iter().flatten() {
            if day_of(day) == Some(day.as_str()) {
                merged.insert(day.clone(), rec.clone());
            }
        }
    }
    let stored_from = merged.keys().next().cloned();
    for (day, rec) in live {
        let old = merged.get(day).cloned().unwrap_or(Value::Null);
        merged.insert(day.clone(), merge_day(&old, rec, truncated));
    }
    let week = days_ending(today, 7);
    let days = match range {
        "today" => days_ending(today, 1),
        "31d" => days_ending(today, 31),
        "all" => {
            let first = match (&stored_from, week.first()) {
                (Some(s), Some(w)) if s < w => s.clone(),
                (_, Some(w)) => w.clone(),
                _ => today.to_string(),
            };
            let n = days_ending(today, SPAN_CAP)
                .iter()
                .filter(|d| **d >= first)
                .count();
            days_ending(today, n.max(7))
        }
        _ => week,
    };

    let mut cloudflare = series(&days, &merged, "cloudflare", &LINES, "Other");
    let workers_ai_billing_usd = take_gateway_workers_ai(&mut cloudflare, &days, &merged);
    let (mut lines, cf_total) = entries(&LINES, "Other", &cloudflare);
    let mut periodic = Vec::new();
    for line in &mut lines {
        let name = line["name"].as_str().unwrap_or_default().to_string();
        let period = days.iter().any(|d| {
            merged
                .get(d)
                .and_then(|r| r["granularity"].as_object())
                .is_some_and(|g| {
                    g.iter()
                        .any(|(k, v)| v == "period" && bucket(k, &LINES, "Other") == name)
                })
        });
        line["kind"] = json!("billed");
        line["granularity"] = json!(if period { "period" } else { "day" });
        if period {
            periodic.push(name);
        }
    }
    if !periodic.is_empty() {
        notes.push(format!(
            "Cloudflare bills {} per billing period, so each day shows an even share of the \
             period.",
            periodic.join(", ")
        ));
    }
    let models = series(&days, &merged, "models", &MODELS, "Other");
    let (by_model, ai_total) = entries(&MODELS, "Other", &models);
    let roles = series(&days, &merged, "roles", &ROLES, "other");
    let (by_role, _) = entries(&ROLES, "other", &roles);

    // Gateway cost per provider, by the answer's names.
    let mut providers: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let mut gateway_anthropic: BTreeMap<String, f64> = BTreeMap::new();
    let mut credit_providers: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    for day in &days {
        let rec = merged.get(day);
        for (slug, usd) in rec
            .and_then(|r| r["gateway_providers"].as_object())
            .into_iter()
            .flatten()
        {
            let name = match slug.as_str() {
                "anthropic" => "Anthropic",
                "cf-anthropic" => "Anthropic (credits)",
                "cf-openai" => "OpenAI (credits)",
                _ => "Other",
            };
            if let Some(provider) = slug
                .strip_prefix("cf-")
                .or((slug == WORKERS_AI).then_some(WORKERS_AI))
            {
                *credit_providers
                    .entry(provider.to_string())
                    .or_default()
                    .entry(day.clone())
                    .or_default() += num(usd);
            }
            *providers
                .entry(name.to_string())
                .or_default()
                .entry(day.clone())
                .or_default() += num(usd);
            if slug == "anthropic" {
                *gateway_anthropic.entry(day.clone()).or_default() += num(usd);
            }
        }
    }
    let (by_provider, _) = entries(
        &["Anthropic", "Anthropic (credits)", "OpenAI (credits)"],
        "Other",
        &providers,
    );

    // The route split and the credits section. A day with no stored route is all BYOK.
    let mut ai_by_day: BTreeMap<String, f64> = BTreeMap::new();
    for by_day in models.values() {
        for (day, usd) in by_day {
            *ai_by_day.entry(day.clone()).or_default() += usd;
        }
    }
    let mut credits_by_day: BTreeMap<String, f64> = BTreeMap::new();
    let mut byok_by_day: BTreeMap<String, f64> = BTreeMap::new();
    let mut billing_usd = 0.0;
    for day in &days {
        let rec = merged.get(day);
        let credits = rec.map_or(0.0, |r| num(&r["gateway_routes"]["credits"]));
        let all = ai_by_day.get(day).copied().unwrap_or(0.0);
        credits_by_day.insert(day.clone(), credits);
        byok_by_day.insert(day.clone(), all - credits);
        billing_usd += rec.map_or(0.0, |r| num(&r["ai_gateway_billing"]));
    }
    let by_route = vec![
        entry("BYOK", Some(&byok_by_day)).0,
        entry("Credits", Some(&credits_by_day)).0,
    ];
    let usage_usd = round6(credits_by_day.values().sum());
    let fee_usd = round6(usage_usd * CREDITS_FEE);
    let credit_entries: Vec<Value> = credit_providers
        .iter()
        .map(|(provider, by_day)| {
            let name = match provider.as_str() {
                "anthropic" => "Anthropic",
                "openai" => "OpenAI",
                "workers-ai" => "Workers AI",
                other => other,
            };
            entry(name, Some(by_day)).0
        })
        .collect();
    let credits = json!({
        "usage_usd": usage_usd,
        "fee_usd": fee_usd,
        "billing_usd": round6(billing_usd),
        "workers_ai_billing_usd": workers_ai_billing_usd,
        "by_provider": credit_entries,
    });

    // Anthropic's own figures replace the gateway's Anthropic cost on the days it reported.
    let mut a_days = serde_json::Map::new();
    let mut a_models: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let mut gateway_models = Map::new();
    let mut swap = 0.0;
    let mut swap_by_day: BTreeMap<String, f64> = BTreeMap::new();
    for day in &days {
        let Some(rec) = merged.get(day) else { continue };
        for (model, e) in rec["gateway_anthropic"].as_object().into_iter().flatten() {
            let slot = gateway_models
                .entry(model.clone())
                .or_insert_with(|| json!({}));
            slot[day.as_str()] = json!({
                "cost_usd": num(&e["cost_usd"]),
                "tokens_in": num(&e["tokens_in"]),
                "tokens_out": num(&e["tokens_out"]),
                "requests": 1,
            });
        }
        let a = &rec["anthropic"];
        if !a.is_object() {
            continue;
        }
        let swapped = num(&a["cost_usd"]) - gateway_anthropic.get(day).copied().unwrap_or(0.0);
        swap += swapped;
        swap_by_day.insert(day.clone(), swapped);
        a_days.insert(
            day.clone(),
            json!({ "cost_usd": num(&a["cost_usd"]), "tokens": a["tokens"] }),
        );
        for (m, usd) in a["by_model"].as_object().into_iter().flatten() {
            *a_models
                .entry(m.clone())
                .or_default()
                .entry(day.clone())
                .or_default() += num(usd);
        }
    }
    let anthropic = if a_days.is_empty() && anthropic_unavailable {
        Value::Null
    } else {
        let mut names: Vec<Value> = Vec::new();
        for (model, by_day) in &a_models {
            names.push(entry(model, Some(by_day)).0);
        }
        let a_total_all: f64 = a_days.values().map(|d| num(&d["cost_usd"])).sum();
        let known = json!({ "by_day": a_days });
        let recon = pigeon_models::billing::reconcile(
            &Value::Object(gateway_models),
            truncated,
            &known,
            &days,
            today,
        );
        for n in recon["notes"].as_array().into_iter().flatten() {
            if let Some(n) = n.as_str() {
                notes.push(n.to_string());
            }
        }
        json!({
            "total": round6(a_total_all),
            "by_model": names,
            "reconciliation": recon,
            "source": "Anthropic Admin API",
        })
    };
    let by_gateway: Vec<_> = GATEWAYS
        .iter()
        .filter_map(|g| {
            let entry = gateway_entry(g, &days, &merged);
            (g.kind != pigeon_core::ai_gateway::GatewayKind::Retired || num(&entry["total"]) != 0.0)
                .then_some(entry)
        })
        .collect();
    let groups = cost_groups(
        &days,
        &merged,
        &cloudflare,
        &ai_by_day,
        &swap_by_day,
        &credits_by_day,
    );
    let mut answer = json!({
        "range": match range { "today" | "31d" | "all" => range, _ => "7d" },
        "days": days,
        "total": round6(cf_total + ai_total + swap + fee_usd),
        "cloudflare": { "total": cf_total, "lines": lines },
        "ai_gateway": { "total": ai_total, "by_model": by_model, "by_role": by_role, "by_provider": by_provider, "by_route": by_route, "by_gateway": by_gateway },
        "credits": credits,
        "anthropic": anthropic,
        "notes": notes,
        "unavailable": unavailable,
        "truncated": truncated,
        "stored_from": stored_from,
        "groups": groups,
    });
    apply_promotional_grants(&mut answer, PROMOTIONAL_GRANTS);
    answer
}

/// The answer's `groups`: `{sites, data, platform}`, each `{total, by_day}` over `days`, from the
/// Cloudflare lines (after Workers AI is counted once), the gateway's model cost with Anthropic's
/// own figures and the credits fee in place, and the stored run estimates. `platform` also says
/// how much of it is model cost, as `model: {total, by_day}`. Pure.
fn cost_groups(
    days: &[String],
    merged: &BTreeMap<String, Value>,
    cloudflare: &BTreeMap<String, BTreeMap<String, f64>>,
    ai_by_day: &BTreeMap<String, f64>,
    swap_by_day: &BTreeMap<String, f64>,
    credits_by_day: &BTreeMap<String, f64>,
) -> Value {
    let mut by: BTreeMap<&str, DayCosts> = BTreeMap::new();
    let mut model = DayCosts::new();
    for (line, by_day) in cloudflare {
        for (day, usd) in by_day {
            *by.entry(group_of(line))
                .or_default()
                .entry(day.clone())
                .or_default() += usd;
        }
    }
    for day in days {
        let m = ai_by_day.get(day).copied().unwrap_or(0.0)
            + swap_by_day.get(day).copied().unwrap_or(0.0)
            + credits_by_day.get(day).copied().unwrap_or(0.0) * CREDITS_FEE;
        model.insert(day.clone(), m);
        *by.entry("platform")
            .or_default()
            .entry(day.clone())
            .or_default() += m;
        let runs: f64 = merged
            .get(day)
            .and_then(|r| r[RUNS].as_object())
            .into_iter()
            .flatten()
            .map(|(_, usd)| num(usd))
            .sum();
        *by.entry("data")
            .or_default()
            .entry(day.clone())
            .or_default() += runs;
    }
    let shape = |costs: Option<&DayCosts>| {
        let (e, _) = entry("", costs);
        json!({ "total": e["total"], "by_day": e["by_day"] })
    };
    let mut out = Map::new();
    for g in GROUPS {
        out.insert(g.to_string(), shape(by.get(g)));
    }
    out["platform"]["model"] = shape(Some(&model));
    Value::Object(out)
}

/// One space's run estimates (a `jobs_list` answer's `jobs`) by the UTC day each run started,
/// on the `days` given: `{day: usd}`, leaving out days with none. Pure.
pub fn runs_by_day(jobs: &Value, days: &[String]) -> BTreeMap<String, f64> {
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    for job in jobs["jobs"].as_array().into_iter().flatten() {
        let usd = num(&job["estimated_usd"]);
        let Some(started) = job["started_ms"].as_i64() else {
            continue;
        };
        if usd == 0.0 {
            continue;
        }
        let day = day_of_ms(started);
        if days.contains(&day) {
            *out.entry(day).or_default() += usd;
        }
    }
    out.into_iter().map(|(d, v)| (d, round6(v))).collect()
}

/// The UTC day (`YYYY-MM-DD`) of a time in milliseconds since the epoch. Pure.
pub fn day_of_ms(ms: i64) -> String {
    // Days since 1970-01-01, then the civil date (Howard Hinnant's algorithm).
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Per-space run estimates laid into day records: `{day: {"runs": {instance: usd}}}`. Pure.
pub fn runs_days(by_space: &BTreeMap<String, BTreeMap<String, f64>>) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for (instance, days) in by_space {
        for (day, usd) in days {
            let rec = out
                .entry(day.clone())
                .or_insert_with(|| Value::Object(Map::from_iter([(RUNS.to_string(), json!({}))])));
            rec[RUNS][instance.as_str()] = json!(usd);
        }
    }
    out
}

/// Whether the daily store is due on `today`, given its `marker` (`{tried, stored}`, or null):
/// not when it already tried today; else the window of days to store, ending today: back to
/// the day after its last success, at least 2 (yesterday and today) and at most
/// [`BACKFILL_DAYS`], which is also the first run's. Pure.
pub fn daily_due(marker: &Value, today: &str) -> Option<usize> {
    if marker["tried"].as_str() == Some(today) {
        return None;
    }
    let days = days_ending(today, BACKFILL_DAYS);
    let window = marker["stored"]
        .as_str()
        .and_then(|d| days.iter().position(|x| x == d))
        .map_or(BACKFILL_DAYS, |i| days.len() - i);
    Some(window.clamp(2, BACKFILL_DAYS))
}

/// The settings value at `key` as JSON; null when none is kept or it does not parse.
async fn read_setting(cx: &Context<'_>, key: &str) -> Result<Value> {
    let kept = crate::users::directory(cx.env, "setting.get", json!({ "key": key })).await?;
    Ok(kept
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null))
}

/// The months that have a stored rollup, sorted.
async fn read_index(cx: &Context<'_>) -> Result<Vec<String>> {
    let index = read_setting(cx, INDEX_KEY).await?;
    let mut months: Vec<String> = index
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    months.sort();
    Ok(months)
}

/// The stored rollups of `wanted` months, month to its `{day: record}`.
async fn read_months(cx: &Context<'_>, wanted: &[String]) -> Result<BTreeMap<String, Value>> {
    let reads = wanted.iter().map(|m| async move {
        let v = read_setting(cx, &month_key(m)).await?;
        Ok::<_, Error>((m.clone(), v))
    });
    futures_util::future::join_all(reads)
        .await
        .into_iter()
        .collect()
}

/// Stores `fresh` months (see [`closed_by_month`]) and adds them to the index.
async fn store(
    cx: &Context<'_>,
    fresh: &BTreeMap<String, BTreeMap<String, Value>>,
    truncated: bool,
) -> Result<()> {
    if fresh.is_empty() {
        return Ok(());
    }
    for (month, days) in fresh {
        let key = month_key(month);
        let merged = merge_month(&read_setting(cx, &key).await?, days, truncated);
        let value = merged.to_string();
        crate::users::directory(cx.env, "setting.put", put_args(&key, &value)).await?;
    }
    let before = read_index(cx).await?;
    let mut all: BTreeSet<String> = before.iter().cloned().collect();
    all.extend(fresh.keys().cloned());
    let after: Vec<String> = all.into_iter().collect();
    if after != before {
        let value = json!(after).to_string();
        crate::users::directory(cx.env, "setting.put", put_args(INDEX_KEY, &value)).await?;
    }
    Ok(())
}

/// A source that failed, for `unavailable`.
fn missing(source: &str, why: &str) -> Value {
    json!({ "source": source, "why": why })
}

/// What one gathering of the sources came to: the live days, the stored months, and what failed.
struct Gathered {
    today: String,
    live: BTreeMap<String, Value>,
    stored: BTreeMap<String, Value>,
    truncated: bool,
    anthropic_missing: bool,
    unavailable: Vec<Value>,
    cf_why: Option<String>,
    ai_why: Option<String>,
}

/// The UTC day it is now.
fn utc_today() -> String {
    let now = String::from(Date::new_0().to_iso_string());
    now.get(..10).unwrap_or_default().to_string()
}

/// Reads the sources for `range` over `window` days ending today. The sources run together,
/// each within its limit; the gateway's logs are listed once the stored months are read, only for
/// the days they do not settle ([`live_window`]). One that fails goes to `unavailable` and the
/// rest still answers.
async fn gather(cx: &Context<'_>, range: &str, window: usize) -> Gathered {
    let today = utc_today();
    let id = cx.account.id.as_str();
    let billing_work = with_token(cx, BILLING_PERMISSION, |t| async move {
        let path = format!("/accounts/{id}/billable-usage");
        pigeon_core::cloudflare::call_fresh(&t, Method::Get, &path, None).await
    });
    let agents_args = json!({ "limit": 100 });
    let anthropic_args = json!({ "provider": "anthropic", "days": window });
    let anthropic_work = within(dispatch(cx, "models_billing", &anthropic_args));
    let agents_work = within(dispatch(cx, "ai_agents_status", &agents_args));
    // The stored months first, then the gateway's logs for only the days they do not settle.
    let gateway_work = async {
        let index_v = within(read_index(cx)).await;
        let wanted = match &index_v {
            Ok(index) => wanted_months(range, index, &today, window),
            Err(_) => Vec::new(),
        };
        let stored_v = within(read_months(cx, &wanted)).await;
        let live_n = match &stored_v {
            Ok(stored) => live_window(&today, window, stored),
            Err(_) => window,
        };
        let models_args = json!({ "days": live_n });
        let models_v = within(dispatch(cx, "models_daily", &models_args)).await;
        (index_v, stored_v, models_v)
    };
    let (billing_v, agents_v, anthropic_v, (index_v, stored_v, models_v)) =
        futures_util::future::join4(billing_work, agents_work, anthropic_work, gateway_work).await;

    let mut unavailable = Vec::new();
    let (mut cf_why, mut ai_why): (Option<String>, Option<String>) = (None, None);
    let hide = |e: Error| e.to_string().replace(id, "{account}");
    let billing = match billing_v {
        Ok(v) => Some(billing_days(&v, &today)),
        Err(why) => {
            let why = why.replace(id, "{account}");
            unavailable.push(missing("billable usage", &why));
            cf_why = Some(format!("Cloudflare billing failed: {why}"));
            None
        }
    };
    let models = match models_v {
        Ok(v) => Some(v),
        Err(e) => {
            let why = hide(e);
            unavailable.push(missing("AI Gateway", &why));
            ai_why = Some(format!("the AI Gateway logs failed: {why}"));
            None
        }
    };
    let roles = match agents_v {
        Ok(v) => Some(roles_of(&v)),
        Err(e) => {
            unavailable.push(missing("agent roles", &hide(e)));
            None
        }
    };
    let anthropic = match anthropic_v {
        Ok(v) => match v["unavailable"]
            .as_array()
            .and_then(|u| u.iter().find(|x| x["source"] == "cost_report"))
        {
            // Without the cost report there is no billed figure to put in place of the gateway's.
            Some(x) => {
                let why = x["why"].as_str().unwrap_or("the cost report failed");
                unavailable.push(missing("Anthropic", why));
                None
            }
            None => Some(v),
        },
        Err(e) => {
            unavailable.push(missing("Anthropic", &hide(e)));
            None
        }
    };
    let truncated = models.as_ref().is_some_and(|m| m["truncated"] == true);
    let live = live_days(
        billing.as_ref(),
        models.as_ref(),
        roles.as_ref(),
        anthropic.as_ref(),
    );

    if let Err(e) = index_v {
        unavailable.push(missing("stored rollups", &hide(e)));
    }
    let stored = match stored_v {
        Ok(s) => s,
        Err(e) => {
            unavailable.push(missing("stored rollups", &hide(e)));
            BTreeMap::new()
        }
    };
    Gathered {
        today,
        live,
        stored,
        truncated,
        anthropic_missing: anthropic.is_none(),
        unavailable,
        cf_why,
        ai_why,
    }
}

/// `cost_daily`: the answer for `args.range` (`today`, `7d`, `31d` or `all`; `7d` when absent),
/// from the stored closed days and the sources read live ([`gather`]). Reads only: the closed
/// days are stored once a day by [`store_daily`].
pub async fn cost_daily(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let range = args["range"].as_str().unwrap_or("7d");
    if !matches!(range, "today" | "7d" | "31d" | "all") {
        return Err(Error::RustError("`range` is today, 7d, 31d or all".into()));
    }
    let window = match range {
        "today" => 1,
        "7d" => 7,
        _ => 31,
    };
    let g = gather(cx, range, window).await;
    let mut answer = assemble(
        range,
        &g.today,
        &g.stored,
        &g.live,
        g.truncated,
        g.anthropic_missing,
        Vec::new(),
        g.unavailable,
    );
    // A stored day read from a cut-short listing keeps the answer's warning.
    let days: Vec<String> = serde_json::from_value(answer["days"].clone()).unwrap_or_default();
    if stored_truncated(&days, &g.stored) {
        answer["truncated"] = json!(true);
    }
    with_status(&mut answer, g.cf_why.as_deref(), g.ai_why.as_deref());
    Ok(answer)
}

/// The daily store's marker, and whether it is due now ([`daily_due`]): the UTC day and the
/// window to store. One Directory read; the platform's scheduled handler asks every minute.
pub async fn daily_check(env: &worker::Env) -> Result<Option<(String, usize)>> {
    let today = utc_today();
    let kept = crate::users::directory(env, "setting.get", json!({ "key": DAILY_KEY })).await?;
    let marker: Value = kept
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    Ok(daily_due(&marker, &today).map(|w| (today, w)))
}

/// Each space's run estimates on the `days` given, by `jobs_list`. A space whose runs cannot be
/// read (no Data, not approved) is left out; its stored figures stay.
async fn run_estimates(
    cx: &Context<'_>,
    days: &[String],
) -> Result<BTreeMap<String, BTreeMap<String, f64>>> {
    let mut out = BTreeMap::new();
    for record in crate::instances::all(cx.env).await? {
        let args = json!({ "instance": record.id });
        if let Ok(jobs) = within(dispatch(cx, crate::jobs::LIST, &args)).await {
            out.insert(record.id.clone(), runs_by_day(&jobs, days));
        }
    }
    Ok(out)
}

/// The daily store: marks `today` tried, gathers the sources over `window` days and each
/// space's run estimates, and stores the closed days (before `today`); then, when the gateway's
/// logs answered, marks `today` stored. Called by the platform's scheduled handler when [`daily_check`] says it is due. Answers
/// what it stored, for the log.
pub async fn store_daily(cx: &Context<'_>, today: &str, window: usize) -> Result<Value> {
    let before =
        crate::users::directory(cx.env, "setting.get", json!({ "key": DAILY_KEY })).await?;
    let before: Value = before
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let mark = |stored: &Value| json!({ "tried": today, "stored": stored }).to_string();
    // Marked tried first, so a slow or failing store runs at most once a day.
    crate::users::directory(
        cx.env,
        "setting.put",
        put_args(DAILY_KEY, &mark(&before["stored"])),
    )
    .await?;
    let window = window.clamp(2, BACKFILL_DAYS);
    let g = gather(cx, "31d", window).await;
    let run_days = days_ending(today, window.max(RUN_DAYS));
    let mut live = g.live;
    match run_estimates(cx, &run_days).await {
        Ok(by_space) => {
            for (day, rec) in runs_days(&by_space) {
                let old = live.get(&day).cloned().unwrap_or(Value::Null);
                live.insert(day, merge_day(&old, &rec, false));
            }
        }
        Err(e) => worker::console_error!("cost daily store: run estimates: {e}"),
    }
    let fresh = closed_by_month(&live, today);
    store(cx, &fresh, g.truncated).await?;
    // Stored only once the gateway's logs were read: else tomorrow's window reaches back to the
    // last day that had them.
    if g.ai_why.is_none() {
        crate::users::directory(
            cx.env,
            "setting.put",
            put_args(DAILY_KEY, &mark(&json!(today))),
        )
        .await?;
    }
    let days: usize = fresh.values().map(BTreeMap::len).sum();
    Ok(json!({ "days": days, "window": window, "unavailable": g.unavailable }))
}
