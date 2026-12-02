//! The settings sheet's capability areas (docs/plans/console-timeline.md, T10–T15).
//!
//! An area groups capabilities a person turns on together: **Site**, **Data**, **Code**, and
//! **Platform** on the home space only, which has no switch. Components, versions and pins are
//! unchanged underneath: an area is a grouping in `console_manifest` ([`capability_areas`]),
//! and its Enable or Disable is one record change across its parts ([`area_record`]), approved
//! once through the console's `instance-put`.
//!
//! The console's own reads here plan that change (`app_area_plan`), plan several email
//! forwarding changes under one passkey (`app_email_forward_plan`), and answer the space's site
//! footer (`app_site_footer`). A plan answers `{instance, version, record, digest, diff}`: the
//! record text to save, its digest (the one `instance-put` checks), and the diff the confirm
//! dialog shows. Pure but for the three `async` reads.

use serde_json::{Map, Value, json};
use worker::{Error, Result};

use crate::Context;
use crate::catalogue;
use crate::console::options::{self, On};
use crate::console::options_read::{Facts, list};
use crate::instances::record::{self, Instance};

/// Plans turning one area on or off.
pub const AREA_PLAN: &str = "app_area_plan";
/// Plans email forwarding changes.
pub const EMAIL_FORWARD_PLAN: &str = "app_email_forward_plan";
/// The space's site footer.
pub const SITE_FOOTER: &str = "app_site_footer";

/// One section of an area: an optional heading and its parts, each a `capability_options`
/// name.
pub struct Section {
    pub title: Option<&'static str>,
    pub parts: &'static [&'static str],
}

/// One capability area.
pub struct Area {
    pub id: &'static str,
    pub title: &'static str,
    /// Only the home space has it.
    pub home_only: bool,
    /// Whether one Enable or Disable turns its parts on or off. Platform has none.
    pub switchable: bool,
    pub sections: &'static [Section],
}

impl Area {
    /// Every part, in order.
    pub fn parts(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.sections.iter().flat_map(|s| s.parts.iter().copied())
    }
}

/// The areas, in the sheet's order (T11). Data also holds `data-read` (reading one approved
/// external bucket, which sits in the store's own field) and `data-ingest-email` (historical
/// mail import into the store), which the phase-0 table left to this slice: both need the store
/// and are read only with it. `jobs` and `observability` are no parts (T13): the job audit comes
/// with ingest and Metrics with the Worker ([`catalogue::defaults`]).
pub const CAPABILITY_AREAS: &[Area] = &[
    Area {
        id: "site",
        title: "Site",
        home_only: false,
        switchable: true,
        sections: &[Section {
            title: None,
            parts: &["publishing", "site_passkeys", "redirects"],
        }],
    },
    Area {
        id: "data",
        title: "Data",
        home_only: false,
        switchable: true,
        sections: &[Section {
            title: None,
            parts: &[
                crate::data_store::NAME,
                "data-read",
                crate::ingest::NAME,
                crate::email::NAME,
                crate::data_store::MAIL_IMPORT,
                crate::digitalocean::NAME,
            ],
        }],
    },
    Area {
        id: "code",
        title: "Code",
        home_only: false,
        switchable: true,
        sections: &[Section {
            title: None,
            parts: &["source", "ci"],
        }],
    },
    Area {
        id: "platform",
        title: "Platform",
        home_only: true,
        switchable: false,
        sections: &[
            Section {
                title: Some("Keys & tokens"),
                parts: &["secrets", "proxy", crate::federation::NAME],
            },
            Section {
                title: Some("Agents"),
                parts: &["models", "ai-agents"],
            },
            Section {
                title: Some("Spaces"),
                parts: &["instances", crate::cloud_scope::NAME],
            },
        ],
    },
];

/// The parts an area's Enable leaves off, for their own section to turn on with what they need:
/// reading one approved external bucket (its store and bucket), and historical mail import,
/// which authorizes signed imports with a key of its own.
pub const OWN_SECTION: &[&str] = &["data-read", crate::data_store::MAIL_IMPORT];

/// The area `id`, if there is one.
pub fn area(id: &str) -> Option<&'static Area> {
    CAPABILITY_AREAS.iter().find(|a| a.id == id)
}

/// A part's title in the sheet: the words a person reads, not the capability's name.
pub fn part_title(name: &str) -> String {
    const NAMED: &[(&str, &str)] = &[
        ("publishing", "Publishing"),
        ("site_passkeys", "Passkey visitors"),
        ("redirects", "Redirects"),
        (crate::data_store::NAME, "Buckets"),
        ("data-read", "Reading storage"),
        (crate::ingest::NAME, "Ingest"),
        (crate::email::NAME, "Email"),
        (crate::data_store::MAIL_IMPORT, "Mail import"),
        (crate::digitalocean::NAME, "DigitalOcean"),
        ("source", "Source"),
        ("ci", "CI"),
        ("secrets", "Secrets"),
        ("proxy", "Tokens"),
        (crate::federation::NAME, "Federation"),
        ("models", "Models"),
        ("ai-agents", "AI agents"),
        ("instances", "Spaces"),
        (crate::cloud_scope::NAME, "Cloud Gateway"),
    ];
    NAMED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, t)| (*t).to_string())
        .unwrap_or_else(|| crate::console::options_read::title(name))
}

/// `console_manifest`'s `capability_areas` for `record`: each area it may have, with each part
/// on or off as `capabilities_options` says ([`list`] over the record alone), and the area
/// `on` when every part is, `off` when none is, else `partial`. Platform only on home.
pub fn capability_areas(record: &Instance) -> Value {
    let home = catalogue::is_home(record);
    let rows = list(&Facts::new(record)).capabilities;
    let row = |name: &str| rows.iter().find(|r| r.name == name);
    let areas: Vec<Value> = CAPABILITY_AREAS
        .iter()
        .filter(|a| home || !a.home_only)
        .map(|a| {
            let (mut on, mut all) = (0, 0);
            let sections: Vec<Value> = a
                .sections
                .iter()
                .map(|s| {
                    let parts: Vec<Value> = s
                        .parts
                        .iter()
                        .map(|name| {
                            let r = row(name);
                            let is_on = r.is_some_and(|r| r.on);
                            all += 1;
                            on += usize::from(is_on);
                            json!({
                                "name": name, "title": part_title(name), "on": is_on,
                                "can_enable": r.is_some_and(|r| r.can_enable),
                            })
                        })
                        .collect();
                    json!({ "title": s.title, "parts": parts })
                })
                .collect();
            let state = match on {
                0 => "off",
                n if n == all => "on",
                _ => "partial",
            };
            json!({
                "id": a.id, "title": a.title, "home_only": a.home_only,
                "switchable": a.switchable, "state": state, "sections": sections,
            })
        })
        .collect();
    Value::Array(areas)
}

// ---- The record as JSON, by dotted path (the layout `catalogue::field_of` names).

fn set_at(v: &mut Value, path: &str, value: Value) {
    let mut at = v;
    let keys: Vec<&str> = path.split('.').collect();
    for k in &keys[..keys.len() - 1] {
        if !at[*k].is_object() {
            at[*k] = Value::Object(Map::new());
        }
        at = &mut at[*k];
    }
    at[keys[keys.len() - 1]] = value;
}

/// Removes the value at `path`, then each object on the way that it leaves empty, as the
/// console's `delAt` does: the platform never writes an empty namespace.
fn remove_at(v: &mut Value, path: &str) {
    let keys: Vec<&str> = path.split('.').collect();
    fn go(v: &mut Value, keys: &[&str]) {
        let Some(o) = v.as_object_mut() else { return };
        match keys {
            [] => {}
            [last] => {
                o.remove(*last);
            }
            [first, rest @ ..] => {
                if let Some(child) = o.get_mut(*first) {
                    go(child, rest);
                    if child.as_object().is_some_and(Map::is_empty) {
                        o.remove(*first);
                    }
                }
            }
        }
    }
    go(v, &keys);
}

/// What Enable writes at a part's field when it is off: `{state: "enabled"}` beside what is
/// there for a profile (publishing names the record's first site, the one a single-site space
/// has), the entry as it is (or `{}`) for a catalogue capability, and nothing for one that is on
/// only by a non-empty list or map (redirects, passkey visitors), which its own section sets.
fn enable_value(record: &Value, name: &str, how: On) -> Option<Value> {
    let field = catalogue::field_of(name);
    let now = options::at(record, &field);
    match how {
        On::State => {
            let mut v = now.as_object().cloned().unwrap_or_default();
            v.insert("state".into(), json!("enabled"));
            if name == "publishing" && !v.contains_key("site") {
                let first = record["sites"][0]["name"].as_str()?;
                v.insert("site".into(), json!(first));
            }
            Some(Value::Object(v))
        }
        On::Entry => Some(if now.is_object() {
            now.clone()
        } else {
            json!({})
        }),
        On::NonEmpty => None,
    }
}

fn parse(v: &Value) -> std::result::Result<Instance, String> {
    serde_json::from_value(v.clone()).map_err(|e| e.to_string())
}

/// The problems `next` has for capability `name` that `record` did not: its declarations' and
/// the catalogue's.
fn new_problems(record: &Instance, next: &Instance, name: &str) -> Vec<String> {
    let had: Vec<String> = options::problems(record)
        .into_iter()
        .map(|p| p.message)
        .chain(catalogue::problems(record))
        .collect();
    options::problems(next)
        .into_iter()
        .filter(|p| p.capability == name)
        .map(|p| p.message)
        .chain(catalogue::problems(next))
        .filter(|m| !had.contains(m))
        .collect()
}

/// `record` with every part of area `id` turned on (`on`) or off, and the defaults that follow
/// ([`catalogue::defaults`]), with a note for each part that stays as it was and why. Enable
/// turns on, in order and until nothing more can, each part that is off and may be enabled
/// with what Enable writes, checked as `instance-put` checks it; Disable removes each part that
/// is on and may be disabled, with what needs it, as each part's Disable does. Refused for an
/// area that has no switch, or that this record may not have. Pure.
pub fn area_record(
    record: &Instance,
    id: &str,
    on: bool,
) -> std::result::Result<(Instance, Vec<String>), String> {
    let a = area(id).ok_or_else(|| format!("there is no area {id}"))?;
    if !a.switchable {
        return Err(format!(
            "{} has no switch: its parts are the platform's own",
            a.title
        ));
    }
    if a.home_only && !catalogue::is_home(record) {
        return Err(format!("{} is the home space's only", a.title));
    }
    let mut next = record.clone();
    let mut notes: Vec<String> = Vec::new();
    if on {
        // A part may need another of the area first (ingest needs the store): try again until
        // a pass turns nothing on.
        let mut tried = Vec::new();
        loop {
            let facts = Facts::new(&next);
            let rows = list(&facts).capabilities;
            let mut accepted = None;
            for name in a.parts() {
                let Some(row) = rows.iter().find(|r| r.name == name) else {
                    continue;
                };
                if row.on || !row.can_enable || tried.contains(&name) {
                    continue;
                }
                let how = facts
                    .decl(name)
                    .map_or_else(|| catalogue::on_of(name), |d| d.on);
                let mut json = facts.json.clone();
                let value = enable_value(&json, name, how).filter(|_| !OWN_SECTION.contains(&name));
                let Some(value) = value else {
                    tried.push(name);
                    notes.push(format!(
                        "{} stays off: set it up in its own section",
                        part_title(name)
                    ));
                    continue;
                };
                set_at(&mut json, &catalogue::field_of(name), value);
                let found = parse(&json).map(|candidate| {
                    let problems = new_problems(&next, &candidate, name);
                    (candidate, problems)
                });
                tried.push(name);
                match found {
                    Ok((candidate, problems)) if problems.is_empty() => {
                        accepted = Some(candidate);
                        break;
                    }
                    Ok((_, problems)) => notes.push(format!(
                        "{} stays off: {}",
                        part_title(name),
                        problems.join(" ")
                    )),
                    Err(_) => notes.push(format!(
                        "{} stays off: set it up in its own section",
                        part_title(name)
                    )),
                }
            }
            drop(facts);
            match accepted {
                Some(candidate) => next = candidate,
                None => break,
            }
        }
        let rows = list(&Facts::new(&next)).capabilities;
        for name in a.parts() {
            if tried.contains(&name) {
                continue;
            }
            if let Some(r) = rows.iter().find(|r| r.name == name && !r.on) {
                let why: Vec<&str> = r.needs.iter().map(|n| n.why.as_str()).collect();
                notes.push(if why.is_empty() {
                    format!("{} stays off: it is not offered here", part_title(name))
                } else {
                    format!("{} stays off: {}", part_title(name), why.join(" "))
                });
            }
        }
    } else {
        let facts = Facts::new(&next);
        let rows = list(&facts).capabilities;
        let mut json = facts.json.clone();
        let mut removed: Vec<String> = Vec::new();
        for name in a.parts() {
            let Some(row) = rows.iter().find(|r| r.name == name) else {
                continue;
            };
            if !row.on {
                continue;
            }
            if !row.can_disable {
                notes.push(format!(
                    "{} stays on: it can't be disabled here",
                    part_title(name)
                ));
                continue;
            }
            for d in std::iter::once(name.to_string()).chain(row.also_removes.iter().cloned()) {
                if !removed.contains(&d) {
                    remove_at(&mut json, &catalogue::field_of(&d));
                    if !a.parts().any(|p| p == d) {
                        notes.push(format!("Also disables {}, which needs {name}", d));
                    }
                    removed.push(d);
                }
            }
        }
        next = parse(&json)?;
    }
    let mut json = serde_json::to_value(&next).map_err(|e| e.to_string())?;
    let mut defaulted = false;
    // What follows a part (the job audit follows ingest) changes with the area that has it;
    // Metrics follows the Worker, and comes on with any area turned on.
    for d in catalogue::defaults(&next) {
        let mine = a.parts().any(|p| p == d.follows) || d.follows == "observability";
        match d.value {
            Some(v) if on && mine => {
                set_at(&mut json, d.field, v);
                defaulted = true;
            }
            None if !on && mine => {
                remove_at(&mut json, d.field);
                defaulted = true;
            }
            _ => {}
        }
    }
    if defaulted {
        next = parse(&json)?;
    }
    Ok((next, notes))
}

/// One diff line, as the console's confirm dialog draws them.
fn line(op: &str, text: String) -> Value {
    json!({ "op": op, "text": text })
}

/// The plan answer for saving `next` over `current`: the record text `instance-put` saves (at
/// the version it was read at), its digest, and the diff, path by path as `record::diff` finds
/// it, after a note per `notes`. Refused when nothing changes.
pub fn plan(
    current: &Instance,
    next: &Instance,
    notes: &[String],
) -> std::result::Result<Value, String> {
    let changes = record::diff(Some(current), next);
    if changes.is_empty() {
        return Err(match notes.first() {
            Some(n) => format!("Nothing changes. {n}."),
            None => "Nothing changes.".into(),
        });
    }
    let text = serde_json::to_string(next).map_err(|e| e.to_string())?;
    let mut diff = vec![line(
        "note",
        format!(
            "record version {} → {}",
            current.version,
            current.version + 1
        ),
    )];
    diff.extend(notes.iter().map(|n| line("note", n.clone())));
    for c in changes {
        if !c.from.is_null() {
            diff.push(line("del", format!("{}: {}", c.path, c.from)));
        }
        if !c.to.is_null() {
            diff.push(line("add", format!("{}: {}", c.path, c.to)));
        }
    }
    Ok(json!({
        "instance": current.id,
        "version": current.version,
        "digest": pigeon_core::oauth::hash(&text),
        "record": text,
        "diff": diff,
    }))
}

/// The `[footer]` of a `branding@1` site's `.pigeon/site.toml`: `{text, alternate, link}`, or
/// null when the file names another template, has no footer, or does not parse. Pure.
pub fn footer(site_toml: &str) -> Value {
    let Ok(v) = site_toml.parse::<toml::Table>() else {
        return Value::Null;
    };
    let branding = v
        .get("template")
        .and_then(|t| t.as_str())
        .is_some_and(|t| t.starts_with("branding@"));
    let Some(f) = v
        .get("footer")
        .and_then(|f| f.as_table())
        .filter(|_| branding)
    else {
        return Value::Null;
    };
    let text = |t: &toml::Table, k: &str| t.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let Some(line) = text(f, "text").filter(|t| !t.trim().is_empty()) else {
        return Value::Null;
    };
    let link = f
        .get("link")
        .and_then(|l| l.as_table())
        .and_then(|l| Some(json!({ "title": text(l, "title")?, "url": text(l, "url")? })));
    json!({ "text": line, "alternate": text(f, "alternate"), "link": link })
}

/// Where `record`'s published site keeps its settings: the site the publishing profile names,
/// when it is built from a `branding` template, and the path of its `.pigeon/site.toml` under
/// the site's content root.
pub fn footer_source(record: &Instance) -> Option<String> {
    let json = serde_json::to_value(record).ok()?;
    let name = pigeon_core::site_publish::site(&json).ok()?["name"].as_str()?;
    let site = record.sites.iter().find(|s| s.name == name)?;
    site.template
        .as_deref()
        .filter(|t| t.starts_with("branding@"))?;
    Some(match site.build.as_deref().map(|b| b.trim_matches('/')) {
        Some(b) if !b.is_empty() => format!("{b}/.pigeon/site.toml"),
        _ => ".pigeon/site.toml".into(),
    })
}

// ---- The reads.

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// The record `args.instance` names, once the caller is an operator of it (as `instance-put`'s
/// membership needs).
async fn operated(cx: &Context<'_>, args: &Value) -> Result<Instance> {
    let id = args["instance"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad("expected an instance ID"))?;
    let person = cx
        .caller
        .map(|c| &c.user)
        .ok_or_else(|| bad("this read needs a person"))?;
    crate::membership::require(cx.env, person, Some(id), crate::membership::Role::Operator).await?;
    crate::instances::one(cx.env, id)
        .await?
        .ok_or_else(|| bad(format!("there is no instance {id}")))
}

/// `app_area_plan {instance, area, on}`: `{instance, version, record, digest, diff}`, and
/// `jobs_audit` (`create` or `reuse`) when turning Data on sets up the job audit bucket, which
/// the `instance-put` change then carries beside `{record, digest}`.
pub async fn area_plan(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let current = operated(cx, args).await?;
    let id = args["area"]
        .as_str()
        .ok_or_else(|| bad("expected an area"))?;
    let on = args["on"]
        .as_bool()
        .ok_or_else(|| bad("expected on: true or false"))?;
    let (mut next, mut notes) = area_record(&current, id, on).map_err(bad)?;
    let mut audit = None;
    if record::jobs_audit_change(Some(&current), &next) {
        // The audit bucket is set up by the save itself (`instance-put`'s `jobs_audit`): read
        // now whether it is made or reused. A link that cannot say leaves the audit for later.
        let host = cx.env.var("PLATFORM_HOST")?.to_string();
        match crate::jobs_audit::configuration_plan(cx.env, &host, &current).await {
            Ok(p) if p["action"] == "after_incumbent_review" => {
                notes.push("Approve incumbent re-review, then plan the Jobs audit bucket.".into());
            }
            Ok(p) => audit = p["action"].as_str().map(str::to_string),
            Err(e) => {
                next.capabilities.remove(catalogue::JOBS);
                if let Some(c) = current.capabilities.get(catalogue::JOBS) {
                    next.capabilities.insert(catalogue::JOBS.into(), c.clone());
                }
                notes.push(format!("The job audit waits: {e}"));
            }
        }
    }
    let mut out = plan(&current, &next, &notes).map_err(bad)?;
    if let Some(a) = audit {
        out["jobs_audit"] = json!(a);
    }
    Ok(out)
}

/// `app_email_forward_plan {instance, changes}`: the same shape as [`area_plan`], for the
/// forwarding changes applied in order ([`crate::email::with_changes`]).
pub async fn email_forward_plan(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let current = operated(cx, args).await?;
    let next = crate::email::with_changes(&current, &args["changes"]).map_err(bad)?;
    plan(&current, &next, &[]).map_err(bad)
}

/// `app_site_footer {instance}`: `{text, alternate, link}`, or null. Read from the published
/// release's commit (the live one `site_releases` names, else the repository's default
/// revision) through `source_read_file`, under the policy as any read of the space.
pub async fn site_footer(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let id = args["instance"]
        .as_str()
        .ok_or_else(|| bad("expected an instance ID"))?;
    let Some(record) = crate::instances::one(cx.env, id).await? else {
        return Ok(Value::Null);
    };
    let Some(path) = footer_source(&record) else {
        return Ok(Value::Null);
    };
    let scope = crate::instances::tools::Scope::new(&record)?;
    let scoped = Context {
        instance: Some(&scope),
        ..*cx
    };
    let releases = crate::dispatch_checked(&scoped, "site_releases", &json!({ "instance": id }))
        .await
        .unwrap_or(Value::Null);
    let live = releases["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["live"] == true)
        .and_then(|r| r["commit"].as_str());
    let mut read = json!({ "instance": id, "path": path });
    if let Some(commit) = live {
        read["revision"] = json!(commit);
    }
    let Ok(file) = crate::dispatch_checked(&scoped, "source_read_file", &read).await else {
        return Ok(Value::Null);
    };
    Ok(file["content"].as_str().map(footer).unwrap_or(Value::Null))
}
