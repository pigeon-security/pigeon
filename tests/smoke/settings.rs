//! The settings sheet (docs/plans/console-timeline.md, T10–T15): its reads on `/app/op`, the
//! capability areas `console_manifest` answers, an area's Enable and Disable and the email
//! forwarding as one record change each, the site footer, the defaults that stop being
//! switches (T13), and its view in the console's assets.

use pigeon_capabilities::console::areas::{
    AREA_PLAN, CAPABILITY_AREAS, EMAIL_FORWARD_PLAN, SITE_FOOTER, area_record, capability_areas,
    footer, footer_source, plan,
};
use pigeon_capabilities::console::ops::{app_read_instance, read_keys};
use pigeon_capabilities::console::page::ASSETS;
use pigeon_capabilities::email::with_changes;
use pigeon_capabilities::instances::data_plan::{SeenData, data_steps};
use pigeon_capabilities::instances::manifest::manifest;
use pigeon_capabilities::instances::plan::{Ledger, Step};
use pigeon_capabilities::instances::record::{Instance, diff};
use pigeon_capabilities::instances::tools::Scope;
use serde_json::{Value, json};

/// The sheet's own reads take the instance, whose viewer role they need, and the sheet's view is
/// served with the shell.
#[test]
fn settings_reads_and_view_are_served() {
    for (name, keys) in [
        (AREA_PLAN, &["instance", "area", "on"][..]),
        (EMAIL_FORWARD_PLAN, &["instance", "changes"][..]),
        (SITE_FOOTER, &["instance"][..]),
    ] {
        assert_eq!(read_keys(name), Some(keys), "{name}");
        let args = json!({ "instance": "docs" });
        assert_eq!(app_read_instance(name, &args), Some(Some("docs")), "{name}");
    }
    assert!(
        ASSETS
            .iter()
            .any(|(path, ..)| *path == "/app/views/settings.js")
    );
}

fn record(v: Value) -> Instance {
    serde_json::from_value(v).unwrap()
}

/// A made-up home space: its site published, its repository read, CI on, the store with mail.
fn home() -> Instance {
    record(json!({
        "id": "home", "title": "Home", "account": { "kind": "home" }, "version": 7,
        "zones": ["example.dev"], "worker": "home-worker",
        "repo": { "kind": "artifacts", "namespace": "example-org", "repo": "home",
                  "source": { "state": "enabled" } },
        "sites": [{ "name": "apex", "bucket": "home-site", "build": "site", "template": "branding@1",
                    "targets": [{ "kind": "subdomain", "label": "preview" }] }],
        "site": { "publishing": { "state": "enabled", "site": "apex" } },
        "ci": { "state": "enabled", "jobs": ["test"] },
        "observability": { "state": "enabled" },
        "data": { "tier": "lite", "email": { "addresses": [{ "local": "alerts" }] } },
    }))
}

/// A made-up linked space with its account: a GitHub repository and nothing else on.
fn linked() -> Instance {
    record(json!({
        "id": "docs", "title": "Docs", "version": 3,
        "account": { "kind": "linked", "account_id": "0123456789abcdef0123456789abcdef" },
        "zones": ["docs.example.org"], "worker": "docs-site",
        "repo": { "kind": "github", "full_name": "example-org/docs" },
        "sites": [{ "name": "blog", "bucket": "docs-site", "targets": [{ "kind": "subdomain", "label": "docs" }] }],
    }))
}

fn area<'a>(areas: &'a Value, id: &str) -> Option<&'a Value> {
    areas.as_array().unwrap().iter().find(|a| a["id"] == id)
}

fn parts(a: &Value) -> Vec<(String, bool)> {
    a["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["parts"].as_array().unwrap())
        .map(|p| (p["name"].as_str().unwrap().to_string(), p["on"] == true))
        .collect()
}

/// The areas are the plan's (T11), each part a capability `capabilities_options` knows, with its
/// state from its parts; Platform only on home, without a switch, in its three sections.
#[test]
fn capability_areas_map_parts_and_state() {
    let names = pigeon_capabilities::console::options_read::names();
    for a in CAPABILITY_AREAS {
        for p in a.parts() {
            assert!(names.contains(&p), "{}: {p} is not a capability", a.id);
            assert!(
                !["jobs", "observability"].contains(&p),
                "{p} is no part (T13)"
            );
        }
    }
    let home = home();
    let areas = capability_areas(&home);
    let ids: Vec<&str> = areas
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["site", "data", "code", "platform"]);
    let site = area(&areas, "site").unwrap();
    assert_eq!(
        parts(site),
        [
            ("publishing".to_string(), true),
            ("site_passkeys".to_string(), false),
            ("redirects".to_string(), false),
        ]
    );
    assert_eq!(site["state"], "partial");
    assert_eq!(site["switchable"], true);
    let code = area(&areas, "code").unwrap();
    assert_eq!(code["state"], "on");
    let data = area(&areas, "data").unwrap();
    let data_parts: Vec<String> = parts(data).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        data_parts,
        [
            "data",
            "data-read",
            "data-ingest",
            "data-email",
            "data-ingest-email",
            "digitalocean"
        ]
    );
    let platform = area(&areas, "platform").unwrap();
    assert_eq!(platform["home_only"], true);
    assert_eq!(platform["switchable"], false);
    let titles: Vec<&Value> = platform["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["title"])
        .collect();
    assert_eq!(
        titles,
        [&json!("Keys & tokens"), &json!("Agents"), &json!("Spaces")]
    );
    assert_eq!(
        parts(platform)
            .into_iter()
            .map(|(n, _)| n)
            .collect::<Vec<_>>(),
        [
            "secrets",
            "proxy",
            "mcp-federation",
            "models",
            "ai-agents",
            "instances",
            "cloud"
        ]
    );

    // A linked space has no Platform, and with nothing on every area is off.
    let linked = linked();
    let areas = capability_areas(&linked);
    assert!(area(&areas, "platform").is_none());
    assert_eq!(area(&areas, "data").unwrap()["state"], "off");
    // Source can be enabled (a repository is there); CI cannot (it needs home's Artifacts).
    let code = area(&areas, "code").unwrap();
    let can = |name: &str| {
        code["sections"][0]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap()["can_enable"]
            .clone()
    };
    assert_eq!(can("source"), true);
    assert_eq!(can("ci"), false);

    // console_manifest carries them beside its unchanged areas.
    let scope = Scope::new(&home).unwrap();
    let m = manifest(&home, &scope, &[], &[], Some(0));
    assert_eq!(m["capability_areas"], capability_areas(&home));
    assert!(m["areas"].is_array());
}

/// The changed paths of `next` over `current`.
fn paths(current: &Instance, next: &Instance) -> Vec<String> {
    diff(Some(current), next)
        .into_iter()
        .map(|c| c.path)
        .collect()
}

/// An area's Enable turns on every part it can in one record change, saying why the others stay
/// off; its Disable turns every part off with what needs it; parts of other areas stay as they
/// were. Platform has no switch, and a linked space no Platform.
#[test]
fn area_plan_turns_every_part_on_or_off() {
    let linked = linked();
    let (next, notes) = area_record(&linked, "code", true).unwrap();
    // Metrics follows the Worker (T13), so it comes on with any area.
    let changed = paths(&linked, &next);
    assert!(
        changed
            .iter()
            .all(|p| p.starts_with("repo.source") || p.starts_with("observability")),
        "{changed:?}"
    );
    assert_eq!(next.source.map(|t| t.enabled()), Some(true));
    assert!(
        notes.iter().any(|n| n.starts_with("CI stays off")),
        "{notes:?}"
    );

    // Site on: publishing names the space's one site; the passkeys and redirects need their
    // own settings. Metrics comes with it, as the space has a Worker (T13).
    let (next, notes) = area_record(&linked, "site", true).unwrap();
    let changed = paths(&linked, &next);
    assert!(
        changed.iter().any(|p| p.starts_with("site.publishing")),
        "{changed:?}"
    );
    assert!(
        changed.iter().any(|p| p.starts_with("observability")),
        "{changed:?}"
    );
    assert!(
        changed
            .iter()
            .all(|p| p.starts_with("site.publishing") || p.starts_with("observability")),
        "{changed:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with("Passkey visitors stays off"))
    );
    assert!(notes.iter().any(|n| n.starts_with("Redirects stays off")));

    // Disable Data on home: the store and its mail go; the site, source and CI stay.
    let home = home();
    let (next, _) = area_record(&home, "data", false).unwrap();
    let changed = paths(&home, &next);
    assert!(!changed.is_empty());
    assert!(changed.iter().all(|p| p.starts_with("data")), "{changed:?}");
    assert!(!next.capabilities.contains_key("data"));
    assert!(!next.capabilities.contains_key("data-email"));
    assert_eq!(next.publishing, home.publishing);
    // Disable Code: source and CI off, nothing else.
    let (next, _) = area_record(&home, "code", false).unwrap();
    let changed = paths(&home, &next);
    assert!(
        changed
            .iter()
            .all(|p| p.starts_with("repo.source") || p.starts_with("ci")),
        "{changed:?}"
    );
    assert!(next.ci.is_none() && next.source.is_none());

    assert!(area_record(&home, "platform", true).is_err());
    assert!(area_record(&home, "nowhere", true).is_err());

    // The answer: the record text at the version it was read, its digest, and the diff.
    let (next, notes) = area_record(&linked, "code", true).unwrap();
    let answer = plan(&linked, &next, &notes).unwrap();
    let text = answer["record"].as_str().unwrap();
    assert_eq!(answer["instance"], "docs");
    assert_eq!(answer["version"], 3);
    assert_eq!(answer["digest"], pigeon_core::oauth::hash(text));
    let saved: Instance = serde_json::from_str(text).unwrap();
    assert_eq!(saved.version, 3);
    let diff = answer["diff"].as_array().unwrap();
    assert_eq!(
        diff[0],
        json!({ "op": "note", "text": "record version 3 → 4" })
    );
    assert!(diff.iter().any(|l| l["op"] == "add"));
    // Nothing to change is refused.
    assert!(plan(&linked, &linked, &[]).is_err());
}

/// The job audit is always on with ingest (T13): turning Data on for a linked space with its
/// account plans its audit bucket in the record, and the Data plan names it.
#[test]
fn audit_default_is_planned_with_ingest() {
    use pigeon_capabilities::jobs_audit::{default_bucket, planned_bucket};
    let linked = linked();
    let (next, notes) = area_record(&linked, "data", true).unwrap();
    for on in ["data", "data-ingest", "data-email"] {
        assert!(next.capabilities.contains_key(on), "{on}: {notes:?}");
    }
    // Mail import and reading storage are each turned on in their own section.
    assert!(!next.capabilities.contains_key("data-ingest-email"));
    assert!(notes.iter().any(|n| n.starts_with("Mail import stays off")));
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with("Reading storage stays off"))
    );
    assert_eq!(
        next.capabilities["jobs"].audit_bucket.as_deref(),
        Some(default_bucket("docs").as_str())
    );
    // Disable takes the job audit with ingest.
    let (off, _) = area_record(&next, "data", false).unwrap();
    assert!(!off.capabilities.contains_key("jobs"));
    assert!(!off.capabilities.contains_key("data"));
    // A store with ingest and no bucket yet: the plan says it waits; once set, it is there.
    let mut v = serde_json::to_value(&linked).unwrap();
    v["data"] = json!({ "tier": "lite", "ingest": {} });
    let ingest = record(v.clone());
    assert_eq!(planned_bucket(&ingest), Some(default_bucket("docs")));
    let audit = |steps: &[Step]| -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Pending { what, .. } if what.contains("audit") => Some("pending".into()),
                Step::Ok { what, name } if what.contains("audit") => Some(format!("ok {name}")),
                Step::CreateBucket { name, .. } if name.ends_with("-jobs-audit") => {
                    Some(format!("create {name}"))
                }
                _ => None,
            })
            .collect()
    };
    let seen = SeenData {
        artifact: Some("a".repeat(64)),
        ..Default::default()
    };
    assert_eq!(
        audit(&data_steps(&ingest, &seen, &Ledger::default(), None)),
        ["pending"]
    );
    v["jobs"] = json!({ "audit_bucket": "docs-jobs-audit" });
    let set = record(v);
    assert_eq!(
        audit(&data_steps(&set, &seen, &Ledger::default(), None)),
        ["ok docs-jobs-audit"]
    );
    let gone = SeenData {
        jobs_audit_bucket: Some(false),
        ..seen.clone()
    };
    assert_eq!(
        audit(&data_steps(&set, &gone, &Ledger::default(), None)),
        ["create docs-jobs-audit"]
    );
    // Without ingest there is no audit step, and home keeps none of its own.
    assert!(audit(&data_steps(&linked, &seen, &Ledger::default(), None)).is_empty());
    assert_eq!(planned_bucket(&home()), None);
}

/// Each kind of forwarding change, applied as `data_email_forward_set` and
/// `data_email_address_set` apply it, in one record change.
#[test]
fn forward_plan_applies_each_change_kind() {
    let home = home();
    let email = |r: &Instance| serde_json::to_value(r).unwrap()["data"]["email"].clone();
    // Default destination, then scope.
    let next = with_changes(
        &home,
        &json!([{ "to": "Person@Example.com" }, { "scope": "all" }]),
    )
    .unwrap();
    assert_eq!(
        email(&next)["forward"],
        json!({ "scope": "all", "to": "person@example.com" })
    );
    // Stop forwarding keeps the scope.
    let stopped = with_changes(&next, &json!([{ "to": null }])).unwrap();
    assert_eq!(email(&stopped)["forward"], json!({ "scope": "all" }));
    // Add an address with its destination; forward an existing one; then to the default.
    let next = with_changes(
        &home,
        &json!([
            { "local": "billing", "add": true, "to": "books@example.com" },
            { "local": "alerts", "to": "oncall@example.com" },
        ]),
    )
    .unwrap();
    let listed = email(&next)["addresses"].clone();
    assert_eq!(
        listed,
        json!([
            { "local": "alerts", "forward": "oncall@example.com" },
            { "local": "billing", "forward": "books@example.com" },
        ])
    );
    let back = with_changes(&next, &json!([{ "local": "alerts", "to": null }])).unwrap();
    assert_eq!(email(&back)["addresses"][0], json!({ "local": "alerts" }));
    // Remove an address.
    let removed = with_changes(&next, &json!([{ "local": "billing", "remove": true }])).unwrap();
    assert_eq!(email(&removed)["addresses"].as_array().unwrap().len(), 1);
    // Refused: nothing, a bad destination, an unknown key, an address not listed.
    for bad in [
        json!([]),
        json!([{ "to": "not an address" }]),
        json!([{ "to": "a@example.com", "colour": "red" }]),
        json!([{ "local": "nobody", "to": "a@example.com" }]),
        json!([{ "local": "alerts", "add": true }]),
        json!([{ "scope": "some" }]),
    ] {
        assert!(with_changes(&home, &bad).is_err(), "{bad}");
    }
    // A space without mail refuses.
    assert!(with_changes(&linked(), &json!([{ "to": "a@example.com" }])).is_err());
    // The plan's diff names the forwarding path.
    let next = with_changes(&home, &json!([{ "to": "person@example.com" }])).unwrap();
    let answer = plan(&home, &next, &[]).unwrap();
    assert!(
        answer["diff"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["op"] == "add" && l["text"].as_str().unwrap().contains("forward")),
        "{answer}"
    );
}

#[test]
fn recipient_mailbox_forwarding_keeps_omitted_fields_and_uses_record_approval() {
    let mut shaped = serde_json::to_value(home()).unwrap();
    shaped["data"]["email"] = json!({
        "recipient_mailboxes": true,
        "forward": { "to": "user@example.test" },
    });
    let current = record(shaped);
    let edited = with_changes(&current, &json!([{ "skip": [" Archive ", "alerts"] }])).unwrap();
    let configured = pigeon_capabilities::email::config(&edited).unwrap();
    assert!(configured.recipient_mailboxes);
    assert_eq!(configured.forward_to.as_deref(), Some("user@example.test"));
    assert_eq!(configured.forward_skip, ["alerts", "archive"]);

    let answer = plan(&current, &edited, &[]).unwrap();
    assert!(
        answer["diff"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line["op"] == "add"
                && line["text"]
                    .as_str()
                    .unwrap()
                    .contains("data.email.forward.skip")),
        "{answer}"
    );
    let card_record: Instance = serde_json::from_str(answer["record"].as_str().unwrap()).unwrap();
    assert_eq!(edited, card_record);

    let stopped = with_changes(&edited, &json!([{ "to": null }])).unwrap();
    let configured = pigeon_capabilities::email::config(&stopped).unwrap();
    assert_eq!(configured.forward_to, None);
    assert_eq!(configured.forward_skip, ["alerts", "archive"]);

    let cleared = with_changes(&edited, &json!([{ "skip": [] }])).unwrap();
    assert_eq!(
        serde_json::to_value(cleared).unwrap()["data"]["email"]["forward"],
        json!({ "to": "user@example.test" })
    );
    for bad in [
        json!([{ "scope": "all" }]),
        json!([{ "local": "alerts", "to": null }]),
        json!([{ "to": false }]),
        json!([{ "skip": null }]),
        json!([{ "skip": ["catch-all"] }]),
        json!([{ "skip": ["alerts", "Alerts"] }]),
        json!([{ "skip": ["alerts+tag"] }]),
    ] {
        assert!(with_changes(&current, &bad).is_err(), "{bad}");
    }
    assert!(with_changes(&home(), &json!([{ "skip": [] }])).is_err());

    let scope = Scope::new(&current).unwrap();
    assert!(
        scope
            .bind("data_email_forward_set", &json!({ "skip": ["alerts"] }))
            .is_ok()
    );
    assert!(
        scope
            .bind("data_email_forward_set", &json!({ "scope": "all" }))
            .is_err()
    );
    assert!(
        scope
            .bind("data_email_address_set", &json!({ "local": "alerts" }))
            .is_err()
    );
    assert!(pigeon_capabilities::approvals::gated(
        "data_email_forward_set"
    ));

    use pigeon_capabilities::console::options_read::{Facts, drawer};
    let drawer = drawer(&Facts::new(&current), "data-email").unwrap();
    let fields: Vec<_> = drawer
        .settings
        .iter()
        .map(|field| field.path.as_str())
        .collect();
    assert_eq!(fields, ["forward.to", "forward.skip"]);
}

#[test]
fn recipient_mailbox_records_require_dedicated_zones_and_omit_legacy_fields() {
    let mut shaped = serde_json::to_value(home()).unwrap();
    for forbidden in [
        json!({ "addresses": [] }),
        json!({ "forward": { "scope": null } }),
    ] {
        shaped["data"]["email"] = forbidden;
        shaped["data"]["email"]["recipient_mailboxes"] = json!(true);
        let error = serde_json::from_value::<Instance>(shaped.clone())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("Remove data.email."), "{error}");
    }

    let mut tenant = linked();
    tenant.shared_sites = true;
    let mut shaped = serde_json::to_value(tenant).unwrap();
    shaped["data"] = json!({ "email": {
        "domain": "mail.docs.example.org",
        "recipient_mailboxes": true,
    } });
    let tenant = record(shaped);
    assert!(
        pigeon_capabilities::email::field_problems(&tenant)
            .iter()
            .any(|(path, message)| path == "recipient_mailboxes" && message.contains("dedicated"))
    );

    let mut legacy = serde_json::to_value(home()).unwrap();
    legacy["data"]["email"]["forward"] = json!({ "skip": [] });
    assert!(
        pigeon_capabilities::email::field_problems(&record(legacy))
            .iter()
            .any(|(path, _)| path == "forward.skip")
    );
}

#[test]
fn recipient_mailbox_list_uses_sightings_without_synthetic_rows() {
    let config = pigeon_ingest::datastore::EmailConfig {
        instance: "home-a".into(),
        domain: "example.test".into(),
        addresses: vec![],
        scope: Default::default(),
        forward_to: Some("user@example.test".into()),
        recipient_mailboxes: true,
        forward_skip: vec!["alerts".into()],
    };
    let rows = json!([
        { "mailbox": "alerts", "count": 2, "newest": "2026-11-01T00:00:00Z" },
        { "mailbox": "billing", "count": 1, "newest": "2026-11-01T00:00:00Z" }
    ]);
    let out = pigeon_capabilities::email::merge_mailboxes(&config, &rows);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["address"], "alerts@example.test");
    assert_eq!(out[0]["count"], 2);
    assert!(out[0]["forward"].is_null());
    assert!(out[0].get("unlisted").is_none());
    assert_eq!(out[1]["forward"], "user@example.test");
}

/// `data_email_status`'s destinations: verified once Cloudflare set its time.
#[test]
fn email_destinations_say_whether_verified() {
    let next = with_changes(
        &home(),
        &json!([{ "to": "person@example.com" }, { "local": "alerts", "to": "oncall@example.com" }]),
    )
    .unwrap();
    let config = pigeon_capabilities::email::config(&next).unwrap();
    let listed = json!([
        { "email": "Person@Example.com", "verified": "2026-11-01T00:00:00Z" },
        { "email": "oncall@example.com", "verified": null },
    ]);
    assert_eq!(
        pigeon_capabilities::email::destinations(&config, &listed),
        [
            json!({ "email": "oncall@example.com", "verified": false }),
            json!({ "email": "person@example.com", "verified": true }),
        ]
    );
}

/// The footer of the space's published `branding@1` site, from its settings file.
#[test]
fn site_footer_reads_branding_footer() {
    let toml = r#"
template = "branding@1"
[site]
title = "example"
description = "A made-up site."
[footer]
text = "© 2026 Example"
alternate = "© 2026 Example, made up"
link = { title = "example.org", url = "https://example.org" }
"#;
    assert_eq!(
        footer(toml),
        json!({
            "text": "© 2026 Example", "alternate": "© 2026 Example, made up",
            "link": { "title": "example.org", "url": "https://example.org" },
        })
    );
    let bare = "template = \"branding@1\"\n[site]\ntitle = \"x\"\ndescription = \"y\"\n[footer]\ntext = \"Only a line\"\n";
    assert_eq!(
        footer(bare),
        json!({ "text": "Only a line", "alternate": null, "link": null })
    );
    assert_eq!(
        footer("template = \"blog@2\"\n[footer]\ntext = \"x\"\n"),
        Value::Null
    );
    assert_eq!(footer("template = \"branding@1\"\n"), Value::Null);
    assert_eq!(footer("not toml ["), Value::Null);
    // Where: the published site's content root; none for a site of another template.
    assert_eq!(
        footer_source(&home()).as_deref(),
        Some("site/.pigeon/site.toml")
    );
    assert_eq!(footer_source(&linked()), None);
}

/// The sheet reads only what the plan lists and writes only `instance-put`, each through the
/// shell; it never sets HTML or an inline style.
#[test]
fn settings_view_names_only_listed_reads_and_writes() {
    const SHEET_READS: &[&str] = &[
        "console_manifest",
        "instances_list",
        "app_area_plan",
        "app_linked_details",
        "app_email_forward_plan",
        "app_site_footer",
        "capabilities_options",
        "data_email_status",
        "data_email_mailboxes",
        "data_ingest_connections",
        "app_mail_backfill_accounts",
        "data_read_list_buckets",
        "source_resolve_revision",
        "ci_jobs",
        "site_releases",
        "ai_agents_models",
    ];
    let js = ASSETS
        .iter()
        .find(|(path, ..)| *path == "/app/views/settings.js")
        .unwrap()
        .2;
    let mut reads = Vec::new();
    for (at, _) in js.match_indices("op(\"") {
        let name = js[at + 4..].split('"').next().unwrap();
        reads.push(name.to_string());
    }
    assert!(!reads.is_empty());
    for name in &reads {
        assert!(
            SHEET_READS.contains(&name.as_str()),
            "settings.js reads {name}"
        );
        assert!(read_keys(name).is_some(), "{name} is not on /app/op");
    }
    // The sheet makes no write itself (docs/plans/console-approvals-home.md, A8): every action
    // it names is one it proposes as a card on Home.
    for (at, _) in js.match_indices("action: \"") {
        let name = js[at + 9..].split('"').next().unwrap();
        assert!(
            ["instance-put", "linked-relink"].contains(&name),
            "settings.js proposes {name}"
        );
    }
    for banned in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        ".style",
        "eval(",
    ] {
        assert!(!js.contains(banned), "settings.js uses {banned}");
    }
    assert!(
        js.contains("page(\"settings\""),
        "settings.js registers the sheet"
    );
}

/// The recorded `console_manifest` answers carry the capability areas their recorded record
/// gives, so fixture mode draws the sheet as the platform would.
#[test]
fn settings_fixtures_match_the_records() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web/fixtures");
    let read = |file: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(format!("{dir}/{file}")).unwrap()).unwrap()
    };
    let list = read("instances_list.json");
    for file in [
        "console_manifest.json",
        "console_manifest.home.json",
        "console_manifest.docs.json",
        "console_manifest.notes.json",
    ] {
        let m = read(file);
        let id = m["instance"]["id"].as_str().unwrap();
        let r = list
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        let want = capability_areas(&record(r.clone()));
        if std::env::var("SETTINGS_PRINT").is_ok() {
            println!("FIXTURE {file} {want}");
            continue;
        }
        assert_eq!(m["capability_areas"], want, "{file}");
    }
}
