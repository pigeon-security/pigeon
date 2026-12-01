//! Capability options (docs/plans/capability-options.md): every declaration in `DECLARED` names
//! real reads, writes and record paths; validation finds what a declaration says; the resolver
//! answers a capability with no declaration (empty sections, Disable), lists every capability
//! the console lists, and its answers have exactly the fields of the console's recorded
//! fixtures; a remote Worker's declaration is checked as it is read.

use std::collections::BTreeMap;

use pigeon_capabilities::console::ops::read_keys;
use pigeon_capabilities::console::options::{
    self, Check, Choices, Connection, Credential, DECLARED, Input, Kind, On, Options, Pattern,
    Probe, Setting, Summary, choice, mono, text, toggle,
};
use pigeon_capabilities::console::options::{SaveInto, Saved};
use pigeon_capabilities::console::options_read::{
    self, Decl, Facts, drawer, list, names, validate_remote,
};
use pigeon_capabilities::console::write::{Step, action};
/// `digitalocean`, declared: the plan's worked example.
use pigeon_capabilities::digitalocean::OPTIONS as DIGITALOCEAN;
use pigeon_capabilities::instances::record::{self, Instance, Rules};
use serde_json::{Value, json};

// ---- the walker: what the smoke test checks of every declaration ----

/// A minimal valid linked record, as JSON, to try paths against.
fn base_record() -> Value {
    json!({ "id": "docs", "title": "Docs", "account": { "kind": "linked" } })
}

/// `value` put at dotted `path` of `v`, making objects on the way.
fn put(v: &mut Value, path: &str, value: Value) {
    let mut at = v;
    let parts: Vec<&str> = path.split('.').filter(|p| !p.is_empty()).collect();
    for (i, p) in parts.iter().enumerate() {
        if !at.is_object() {
            *at = json!({});
        }
        let o = at.as_object_mut().unwrap();
        if i + 1 == parts.len() {
            o.insert((*p).to_string(), value);
            return;
        }
        at = o.entry((*p).to_string()).or_insert_with(|| json!({}));
    }
    *at = value;
}

/// Whether the record type has a field at `path` (dotted, from the record's root): a record with
/// a value there parses, or fails for any reason but an unknown field.
fn resolves(path: &str, value: Value) -> bool {
    let mut r = base_record();
    put(&mut r, path, value);
    match serde_json::from_value::<Instance>(r) {
        Ok(_) => true,
        Err(e) => !e.to_string().contains("unknown field"),
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (false, true) => a.to_string(),
        (false, false) => format!("{a}.{b}"),
    }
}

fn instance_read(tool: &str) -> bool {
    read_keys(tool).is_some_and(|k| k.contains(&"instance"))
}

/// The setting `s` at `field` (the record path its path is under); `wrap` puts a probe value
/// where the setting sits (a row inside a list, an item inside a map).
fn walk_setting(name: &str, field: &str, s: &Setting, out: &mut Vec<String>) {
    let at = join(field, s.path);
    // A modes setting's path names the choice: each mode's writes are the record's paths.
    if let Kind::Modes { modes } = s.kind {
        for m in modes {
            for w in m.writes {
                let path = join(field, w.path);
                if !resolves(&path, json!(true)) && !resolves(&path, json!("x")) {
                    out.push(format!(
                        "{name}: mode {} writes {path}, not in the record",
                        m.value
                    ));
                }
            }
        }
        return;
    }
    let probe = match s.kind {
        Kind::Toggle => json!(true),
        Kind::List { .. } | Kind::Multi { .. } => json!(["x"]),
        Kind::Rows { .. } => json!([]),
        _ => json!("x"),
    };
    if !resolves(&at, probe) {
        out.push(format!("{name}: setting {at} is not in the record"));
    }
    if let Kind::Rows {
        key, map, columns, ..
    } = s.kind
    {
        // An empty key: rows with no one distinct column (federation grants), never a map.
        if (map || !key.is_empty()) && !columns.iter().any(|c| c.path == key) {
            out.push(format!("{name}: rows {at} key {key} is not a column"));
        }
        for c in columns {
            if map && c.path == key {
                continue;
            }
            let row = {
                let mut row = json!({});
                put(&mut row, c.path, json!("x"));
                row
            };
            let value = if map {
                json!({ "x": row })
            } else {
                json!([row])
            };
            let mut r = base_record();
            put(&mut r, &at, value);
            if let Err(e) = serde_json::from_value::<Instance>(r)
                && e.to_string().contains("unknown field")
            {
                out.push(format!(
                    "{name}: column {at}.{} is not in the record",
                    c.path
                ));
            }
        }
    }
}

fn walk_credential(name: &str, c: &Credential, out: &mut Vec<String>) {
    if action(c.set).is_none() {
        out.push(format!(
            "{name}: credential {} set {} is not a write",
            c.id, c.set
        ));
    }
    let offer_reads = c
        .offers
        .iter()
        .flat_map(|o| o.writes)
        .filter_map(|w| match w.value {
            options::PutValue::Answer { tool, .. } => Some(tool),
            _ => None,
        });
    for read in std::iter::once(c.status.tool)
        .chain(c.verify)
        .chain(offer_reads)
    {
        if !instance_read(read) {
            out.push(format!(
                "{name}: credential {} read {read} is not a console read taking instance",
                c.id
            ));
        }
    }
}

/// A value a saved setting may hold: a text's smallest whole number its check passes (a
/// limit's), a toggle's `true`, else a provider name.
fn sample(s: &Setting) -> Value {
    match s.kind {
        Kind::Text {
            pattern: Some(p), ..
        } => (0..100)
            .map(|n| n.to_string())
            .find(|t| (p.check)(t))
            .map_or(Value::Null, Value::String),
        Kind::Toggle => json!(true),
        _ => json!("anthropic"),
    }
}

/// A saved group (phase 7): its write is an action and its read a console read taking no
/// arguments, and the change its settings make (each at its path) passes the action's own
/// check, so `begin` takes what the drawer sends unchanged.
fn walk_saved(name: &str, g: &Saved, out: &mut Vec<String>) {
    if !options_read::plain_read(g.read) {
        out.push(format!(
            "{name}: saved {} read {} is not a console read taking no arguments",
            g.id, g.read
        ));
    }
    let Some(a) = action(g.action) else {
        out.push(format!(
            "{name}: saved {} write {} is not a write",
            g.id, g.action
        ));
        return;
    };
    for (path, _) in g.from {
        if !g.settings.iter().any(|s| s.path == *path) {
            out.push(format!("{name}: saved {} from {path} is no setting", g.id));
        }
    }
    let (target, change) = match g.into {
        SaveInto::Target => {
            if g.settings.len() != 1 || !matches!(g.settings[0].kind, Kind::Toggle) {
                out.push(format!(
                    "{name}: saved {} into target is not one toggle",
                    g.id
                ));
            }
            (json!("on"), Value::Null)
        }
        into => {
            let mut change = json!({});
            for s in g.settings {
                let mut v = sample(s);
                if into == SaveInto::Numbers {
                    v = json!(v.as_str().and_then(|t| t.parse::<u64>().ok()));
                }
                put(&mut change, s.path, v);
            }
            (
                json!(match a.target {
                    pigeon_capabilities::console::write::Target::Fixed(w) => w,
                    _ => "",
                }),
                change,
            )
        }
    };
    if let Err(e) = a.target(&target) {
        out.push(format!("{name}: saved {} target refused: {e}", g.id));
    }
    for step in [Step::Begin, Step::Finish] {
        if let Err(e) = a.change(&change, step) {
            out.push(format!("{name}: saved {} change refused: {e}", g.id));
        }
    }
}

/// What is wrong with declaration `o` of capability `name`: names that are no real read or
/// write, paths not in the record, rows keys that are no column.
fn walk(name: &str, o: &Options) -> Vec<String> {
    let mut out = Vec::new();
    let field = pigeon_capabilities::catalogue::field_of(name);
    for s in o.settings {
        walk_setting(name, &field, s, &mut out);
    }
    for c in o.connections {
        match c {
            Connection::Credential(c) => walk_credential(name, c, &mut out),
            Connection::Collection {
                path,
                item,
                credentials,
                ..
            } => {
                let items = join(&field, path);
                for s in *item {
                    walk_setting(name, &format!("{items}.x"), s, &mut out);
                }
                for c in *credentials {
                    walk_credential(name, c, &mut out);
                }
            }
            Connection::Saved(g) => walk_saved(name, g, &mut out),
        }
    }
    for c in o.checks {
        match c {
            Check::Read { id, tool, .. } => {
                if !instance_read(tool) {
                    out.push(format!(
                        "{name}: check {id} read {tool} is not a console read"
                    ));
                }
            }
            Check::Each { id, list, tool, .. } => {
                for read in [list, tool] {
                    if !instance_read(read) {
                        out.push(format!(
                            "{name}: check {id} read {read} is not a console read"
                        ));
                    }
                }
            }
            Check::Planned {
                id,
                status,
                start,
                cancel,
                ..
            } => {
                if !instance_read(status) {
                    out.push(format!(
                        "{name}: check {id} status {status} is not a console read"
                    ));
                }
                for w in std::iter::once(start).chain(cancel.iter()) {
                    if action(w).is_none() {
                        out.push(format!("{name}: check {id} write {w} is not a write"));
                    }
                }
            }
        }
    }
    out
}

// ---- test-only declarations, modelled on the plan's worked examples ----

fn host(s: &str) -> bool {
    s.contains('.')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_uppercase())
}
fn https(s: &str) -> bool {
    s.starts_with("https://") && !s.contains(['?', '#'])
}

/// `redirects`: one rows setting, the field itself.
const REDIRECTS: Options = Options {
    on: On::NonEmpty,
    effect: "Removes every redirect; those hosts stop answering.",
    summary: &[Summary::Rows {
        path: "",
        show: "{host} → {to}",
    }],
    settings: &[Setting {
        path: "",
        label: "Redirects",
        hint: "",
        kind: Kind::Rows {
            key: "host",
            map: false,
            max: 20,
            columns: &[
                mono(
                    "host",
                    "Host",
                    Pattern {
                        regex: "^[a-z0-9.-]+$",
                        check: host,
                    },
                ),
                mono(
                    "to",
                    "Redirect to",
                    Pattern {
                        regex: "^https://[^?#\\s]+$",
                        check: https,
                    },
                ),
                choice(
                    "status",
                    "Status",
                    &[
                        ("301", "301"),
                        ("302", "302"),
                        ("307", "307"),
                        ("308", "308"),
                    ],
                ),
                toggle("keep_path", "Keep path"),
            ],
        },
        optional: false,
        shown_if: None,
    }],
    connections: &[],
    checks: &[],
    rules: &[],
    attention: None,
};

/// A declaration naming what does not exist.
const BROKEN: Options = Options {
    on: On::Entry,
    effect: "",
    summary: &[],
    settings: &[
        text("no_such_setting", "Nope", ""),
        Setting {
            path: "",
            label: "Rows",
            hint: "",
            kind: Kind::Rows {
                key: "missing",
                map: false,
                max: 0,
                columns: &[text("host", "Host", "")],
            },
            optional: true,
            shown_if: None,
        },
    ],
    connections: &[
        Connection::Credential(Credential {
            id: "x",
            label: "X",
            scope: "",
            input: Input::Single,
            shown_if: None,
            status: Probe {
                tool: "no_such_read",
                at: "state",
                states: &[],
            },
            set: "no-such-write",
            verify: Some("site_rollback"),
            held: None,
            offers: &[],
        }),
        Connection::Saved(Saved {
            id: "s",
            label: "S",
            hint: "",
            action: "agents-config",
            read: "digitalocean_status",
            from: &[("nowhere", "x")],
            into: SaveInto::Numbers,
            home: true,
            settings: &[
                text("max_live_runs", "Live runs", ""),
                text("no_such_cap", "Nope", ""),
            ],
        }),
    ],
    checks: &[Check::Planned {
        id: "c",
        label: "C",
        shown_if: None,
        status: "digitalocean_droplet_status",
        start: "no-such-start",
        cancel: None,
        facts: &[],
    }],
    rules: &[],
    attention: None,
};

#[test]
fn every_declaration_names_real_reads_writes_and_record_paths() {
    for (name, o) in DECLARED {
        assert_eq!(walk(name, o), Vec::<String>::new(), "{name}");
        // A declaration reads back in its serialized shape, as a remote Worker's would.
        let _ = Decl::of(o);
    }
    // The walker on the plan's worked examples finds nothing wrong.
    for (name, o) in [("digitalocean", &DIGITALOCEAN), ("redirects", &REDIRECTS)] {
        assert_eq!(walk(name, o), Vec::<String>::new(), "{name}");
    }
    // And on one that names what does not exist, it finds each.
    let found = walk("digitalocean", &BROKEN);
    for part in [
        "setting cloud.digitalocean.no_such_setting is not in the record",
        "key missing is not a column",
        "set no-such-write is not a write",
        "read no_such_read is not a console read",
        "read site_rollback is not a console read",
        "write no-such-start is not a write",
        "saved s read digitalocean_status is not a console read taking no arguments",
        "saved s from nowhere is no setting",
        "saved s change refused",
    ] {
        assert!(found.iter().any(|f| f.contains(part)), "{part}: {found:?}");
    }
}

// ---- validation ----

fn record(v: Value) -> Instance {
    serde_json::from_value(v).unwrap()
}

fn docs() -> Instance {
    record(json!({
        "id": "docs", "title": "Docs", "version": 4,
        "account": { "kind": "linked", "account_id": "0123456789abcdef0123456789abcdef" },
        "zones": ["docs.example.org"], "worker": "docs-site",
        "repo": { "kind": "github", "full_name": "example-org/docs" },
    }))
}

#[test]
fn validation_finds_what_declarations_say() {
    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    // A record shaped as the stored ones are (a linked instance with DigitalOcean on: its team,
    // a Spaces bucket and region, runner checks) gains no problem from the declarations.
    let mut stored = serde_json::to_value(docs()).unwrap();
    stored["worker"] = json!("docs-example");
    stored["capabilities"] = json!({ "secrets": {} });
    stored["cloud"] = json!({
        "gateway": { "placement": "inline" },
        "digitalocean": {
            "team_id": "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0",
            "spaces": { "region": "tor1", "bucket": "example-vault-a1b2c3-import" },
            "droplet_health": true
        }
    });
    for r in [
        record(stored.clone()),
        record(json!({ "id": "x", "title": "X", "account": { "kind": "linked" } })),
    ] {
        assert_eq!(options::problems(&r), Vec::new(), "{}", r.id);
        assert_eq!(
            record::validate(&r, &[], &rules),
            Vec::<String>::new(),
            "{}",
            r.id
        );
    }
    // DigitalOcean's settings, checked by its declaration at their paths: the team is required,
    // the region is one Spaces offers, the bucket a bucket name.
    let mut bad = stored.clone();
    bad["cloud"]["digitalocean"]["team_id"] = Value::Null;
    bad["cloud"]["digitalocean"]["spaces"] = json!({ "region": "xyz9", "bucket": "No_Such" });
    let found = options::problems(&record(bad));
    let paths: Vec<&str> = found.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(
        paths,
        ["team_id", "spaces.region", "spaces.bucket"],
        "{found:?}"
    );
    assert_eq!(found[0].message, "DigitalOcean team ID is required.");
    // The Spaces regions it offers are the ones the platform accepts.
    assert_eq!(
        pigeon_capabilities::digitalocean::spaces::REGION_CHOICES
            .iter()
            .map(|(r, _)| *r)
            .collect::<Vec<_>>(),
        pigeon_cloud::digitalocean_spaces::REGIONS
    );
    // No other capability takes them: the catalogue still refuses each there.
    let mut other = serde_json::to_value(docs()).unwrap();
    other["capabilities"] = json!({ "secrets": {
        "team_id": "t", "spaces": { "region": "tor1", "bucket": "abc" }, "droplet_health": true
    } });
    let found = record::validate(&record(other), &[], &rules);
    for what in ["a team_id", "a Spaces binding", "Droplet health checks"] {
        assert!(
            found
                .iter()
                .any(|p| p == &format!("The capability \"secrets\" does not accept {what}.")),
            "{what}: {found:?}"
        );
    }

    // A declared pattern, maximum and required setting, each named by its path.
    let mut r = serde_json::to_value(docs()).unwrap();
    r["cloud"] = json!({
        "gateway": {},
        "digitalocean": { "team_id": "bad team!", "spaces": { "region": "nyc3", "bucket": "ok-bucket" } }
    });
    let r = record(r);
    let json = serde_json::to_value(&r).unwrap();
    let found = options::problems_of(&r, &json, "digitalocean", &DIGITALOCEAN);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].capability, "digitalocean");
    assert_eq!(found[0].path, "team_id");
    assert!(
        found[0]
            .message
            .starts_with("DigitalOcean team ID is not valid")
    );

    // Rows: each row's columns by `<path>.<index>.<column>`, the key distinct, the maximum.
    let mut r = serde_json::to_value(docs()).unwrap();
    r["network"] = json!({ "redirects": [
        { "host": "www.docs.example.org", "to": "https://docs.example.org/" },
        { "host": "www.docs.example.org", "to": "http://docs.example.org/" },
    ]});
    let r = record(r);
    let json = serde_json::to_value(&r).unwrap();
    let found = options::problems_of(&r, &json, "redirects", &REDIRECTS);
    let paths: Vec<&str> = found.iter().map(|p| p.path.as_str()).collect();
    assert!(paths.contains(&"1.host"), "{found:?}");
    assert!(paths.contains(&"1.to"), "{found:?}");
    // Off: nothing is checked.
    let json = serde_json::to_value(docs()).unwrap();
    assert!(options::problems_of(&docs(), &json, "redirects", &REDIRECTS).is_empty());
}

// ---- the resolver ----

/// The record the console's fixtures were recorded from, near enough.
fn recorded() -> Instance {
    let mut r = serde_json::to_value(docs()).unwrap();
    r["cloud"] = json!({
        "gateway": {},
        "digitalocean": {
            "team_id": "team-7f3a2c",
            "spaces": { "region": "ams3", "bucket": "docs-archive" },
            "droplet_health": true
        }
    });
    r["network"] = json!({ "redirects": [
        { "host": "www.docs.example.org", "to": "https://docs.example.org/" },
        { "host": "old.docs.example.org", "to": "https://docs.example.org/archive/", "status": 302, "keep_path": false },
    ]});
    r["repo"]["source"] = json!({ "state": "enabled" });
    // Phase 3's settings: a published and gated site, the data store with mail, Jobs' audit
    // bucket and a federation grant.
    r["sites"] = json!([{ "name": "docs", "bucket": "docs-site",
                          "targets": [{ "kind": "subdomain", "label": "docs" }] }]);
    r["site"] = json!({ "publishing": { "state": "enabled", "site": "docs" },
                        "passkeys": { "docs": { "allow": ["site"] } } });
    r["cloud"]["gateway"] = json!({ "placement": "inline" });
    r["data"] = data_shaped();
    r["jobs"] = json!({ "audit_bucket": "docs-jobs-audit" });
    r["instance"] = json!({ "mcp-federation": { "federation": [{
        "peer": "pigeon.dev", "person": "p-7f3a2c", "all_apps": true,
        "tools": ["digitalocean_droplet_status"] }] } });
    record(r)
}

/// A `data` field shaped like the stored records' (made-up values): bucket connections on
/// Backblaze (one with a pinned runner), Scaleway (with its project) and DigitalOcean; a minted
/// large-file key on a store in its own Worker; email addresses and a forward.
fn data_shaped() -> Value {
    json!({
        "placement": "own_worker",
        "multipart_mint": true,
        "ingest": { "connections": {
            "archive": { "provider": "backblaze", "name": "archive", "region": "ca-east-006",
                         "bucket": "docs-archive-2024" },
            "archive-misc": { "provider": "backblaze", "name": "archive-misc",
                "region": "ca-east-006", "bucket": "docs-archive-misc",
                "runtime": {
                    "image": "registry.cloudflare.com/0123456789abcdef0123456789abcdef/pigeon-ingest-runner@sha256:506512155ce03952ecb9f3406dcee18db6f47a36cdb4199ef0967eb31d88092e",
                    "revision": "cd5a6eec81cb844ba08b4a45c52c766cbdbb9a5a"
                } },
            "mail": { "provider": "scaleway", "project": "3e0aa338-3f3a-41d4-a511-f1e81704df38",
                      "region": "fr-par", "bucket": "docs-mail" },
            "photos": { "provider": "digitalocean", "region": "ams3", "bucket": "docs-photos" }
        } },
        "email": {
            "addresses": [{ "local": "hello" }, { "local": "billing", "forward": "accounts@example.net" }],
            "forward": { "scope": "all", "to": "owner@example.net" }
        }
    })
}

/// What `data_ingest_connections` and `data_ingest_multipart_check` answer for [`recorded`].
fn data_probes(f: &mut Facts<'_>) {
    f.probes.insert(
        "data_ingest_connections".into(),
        json!({ "instance": "docs", "version": 4, "connections": [
            // The instance is linked with a store in its own Worker: each connection may move
            // its key to the owning account, with the generation that would stage.
            { "name": "archive", "state": "configured", "generation": "g2", "reseal_pending": false,
              "owning_account_generation": "kq3V0rZ8yX1bN4mT7cW2eH5jL9pA6sD0fG3hK8uQ1oE" },
            { "name": "archive-misc", "state": "missing", "generation": null, "reseal_pending": false,
              "owning_account_generation": "Zt6Yb2Nc8Vd4Xe0Wf7Ug3Th9Si5Rj1Qk6Pl2Om8Nn4M" },
            { "name": "mail", "state": "configured", "generation": "g3", "reseal_pending": false,
              "compute": { "generation": null, "slot": "DATA_INGEST_SCW_DOCS_1",
                           "fingerprint": "c".repeat(43), "scaleway": "ready" } },
            { "name": "photos", "state": "scope_changed", "generation": "g1", "reseal_pending": false,
              "compute": { "generation": null, "slot": "DATA_INGEST_DO_DOCS_1", "team": "team-7f3a2c",
                           "fingerprint": null, "digitalocean": "missing" } }
        ]}),
    );
    f.probes.insert(
        "data_ingest_multipart_check".into(),
        // A key saved and not yet bound, as the console's `data` fixture was recorded.
        json!({ "instance": "docs", "available": true, "state": "saved",
                "saved_fingerprint": "4be1d0c9a3f27e6b58d1c0a9e7f3b2d4c6a8e0f1b3d5c7a9e1f3b5d7c9a1e3f5" }),
    );
}

fn facts(r: &Instance) -> Facts<'_> {
    let mut f = Facts::new(r);
    for (name, o) in [("digitalocean", &DIGITALOCEAN), ("redirects", &REDIRECTS)] {
        f.remote.insert(name.to_string(), Decl::of(o));
    }
    f.probes = BTreeMap::from([
        (
            "digitalocean_status".to_string(),
            json!({ "state": "connected" }),
        ),
        (
            "digitalocean_spaces_status".to_string(),
            json!({ "state": "unverified" }),
        ),
        (
            "digitalocean_droplet_status".to_string(),
            json!({
                "credential": "missing", "can_start": false, "run": null,
                "plan": { "region": "tor1", "size": "s-1vcpu-512mb-10gb", "max_minutes": 15,
                          "estimated_usd": 0.01, "fingerprint": "f".repeat(43) }
            }),
        ),
    ]);
    f.expiry = json!({ "credentials": [
        { "name": "token", "expiry": { "kind": "at", "at_ms": 1803513600000u64 } }
    ]});
    // What the data Worker's own section adds, as the hosted capabilities say at run time.
    f.sections
        .insert("data".into(), vec!["Data › Browse".into()]);
    // The sources the server resolves with I/O, as their reads answer.
    f.sources.insert(
        "instances".into(),
        options_read::peers(
            r,
            &json!([
                { "id": "docs", "title": "Docs", "account": { "kind": "linked" } },
                { "id": "pigeon.dev", "title": "pigeon", "account": { "kind": "home" } },
                { "id": "other", "title": "Other", "account": { "kind": "linked" } },
            ]),
        ),
    );
    f.sources.insert(
        "members".into(),
        vec![options::ChoiceAnswer::plain(
            "p-7f3a2c",
            "Ada",
            json!("p-7f3a2c"),
        )],
    );
    f.sources.insert(
        "jobs_audit_buckets".into(),
        options_read::audit_choices(&json!({ "bucket": "docs-jobs-audit", "action": "reuse" })),
    );
    data_probes(&mut f);
    f
}

/// Whether `ours` has exactly the keys of `recorded`, recursively: objects key for key; in an
/// array, each recorded element against one of ours of the same `kind`. A null on either side
/// says nothing of the other's shape.
fn same_shape(path: &str, ours: &Value, recorded: &Value, out: &mut Vec<String>) {
    match (ours, recorded) {
        (Value::Object(a), Value::Object(b)) => {
            let ka: Vec<&String> = a.keys().collect();
            let kb: Vec<&String> = b.keys().collect();
            if ka != kb {
                out.push(format!("{path}: {ka:?} != {kb:?}"));
                return;
            }
            // A setting's `value` and an item's `values` are record data, not the contract's
            // shape: their keys are whatever the record holds.
            for (k, v) in b
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "value" | "values"))
            {
                same_shape(&format!("{path}.{k}"), &a[k], v, out);
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for (i, rv) in b.iter().enumerate() {
                let mine = a
                    .get(i)
                    .filter(|o| o.get("kind") == rv.get("kind"))
                    .or_else(|| a.iter().find(|o| o.get("kind") == rv.get("kind")));
                if let Some(o) = mine {
                    same_shape(&format!("{path}[{i}]"), o, rv, out);
                }
            }
        }
        _ => {}
    }
}

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/src/console/web/fixtures/{name}",
        concat!(env!("CARGO_MANIFEST_DIR"))
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

#[test]
fn resolved_answers_have_the_fixtures_fields() {
    let r = recorded();
    let f = facts(&r);
    // Phase 7's drawers are home's: recorded from a home record.
    let home_checked = ["models", "ai-agents", "land"];
    let checked = [
        "digitalocean",
        "redirects",
        "source",
        "data-ingest",
        "publishing",
        "site_passkeys",
        "ci",
        "cloud",
        "data",
        "jobs",
        "mcp-federation",
        "data-email",
    ];
    // Every recorded drawer is checked: each has exactly the Drawer's fields.
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web/fixtures");
    for entry in std::fs::read_dir(dir).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if let Some(name) = file
            .strip_prefix("capability_options.")
            .and_then(|n| n.strip_suffix(".json"))
        {
            assert!(
                checked.contains(&name) || home_checked.contains(&name),
                "{file} is not checked"
            );
        }
    }
    // `PIGEON_RECORD_FIXTURES=data-ingest,list` re-records those drawers (`list`: the list)
    // from the resolver, as docs/plans/capability-options.md asks (never hand-written), before
    // checking them. A file keeps its own key order: the answer's fields in order, or sorted
    // where it was recorded sorted.
    if let Some(names) = std::env::var_os("PIGEON_RECORD_FIXTURES") {
        let names = names.into_string().unwrap();
        let write = |file: &str, answer: Value, ordered: String| {
            let path = format!("{dir}/{file}");
            let was = std::fs::read_to_string(&path).unwrap_or_default();
            let sorted = serde_json::from_str::<Value>(&was)
                .is_ok_and(|v| serde_json::to_string_pretty(&v).unwrap() == was.trim_end());
            let text = if sorted {
                serde_json::to_string_pretty(&answer).unwrap()
            } else {
                ordered
            };
            std::fs::write(path, text + "\n").unwrap();
        };
        for name in names.split(',') {
            if name == "list" {
                write(
                    "capabilities_options.json",
                    serde_json::to_value(list(&f)).unwrap(),
                    serde_json::to_string_pretty(&list(&f)).unwrap(),
                );
                continue;
            }
            assert!(checked.contains(&name), "{name} is not a recorded drawer");
            let d = drawer(&f, name).unwrap();
            write(
                &format!("capability_options.{name}.json"),
                serde_json::to_value(&d).unwrap(),
                serde_json::to_string_pretty(&d).unwrap(),
            );
        }
    }
    for name in checked {
        let ours = serde_json::to_value(drawer(&f, name).unwrap()).unwrap();
        let mut out = Vec::new();
        same_shape(
            name,
            &ours,
            &fixture(&format!("capability_options.{name}.json")),
            &mut out,
        );
        assert_eq!(out, Vec::<String>::new(), "{name}");
    }
    let h = home();
    let hf = home_facts(&h);
    for name in home_checked {
        let ours = serde_json::to_value(drawer(&hf, name).unwrap()).unwrap();
        let mut out = Vec::new();
        same_shape(
            name,
            &ours,
            &fixture(&format!("capability_options.{name}.json")),
            &mut out,
        );
        assert_eq!(out, Vec::<String>::new(), "{name}");
    }
    let ours = serde_json::to_value(list(&f)).unwrap();
    let mut out = Vec::new();
    same_shape(
        "list",
        &ours,
        &fixture("capabilities_options.json"),
        &mut out,
    );
    assert_eq!(out, Vec::<String>::new());

    // The recorded digitalocean drawer, resolved: values, states, writes ready to send.
    let d = drawer(&f, "digitalocean").unwrap();
    assert!(d.declared && d.on && !d.read_only);
    assert_eq!(d.field, "cloud.digitalocean");
    assert_eq!(d.settings[0].value, json!("team-7f3a2c"));
    assert_eq!(d.settings[0].record_path, "cloud.digitalocean.team_id");
    let d_json = serde_json::to_value(&d).unwrap();
    let conns = d_json["connections"].as_array().unwrap();
    assert_eq!(conns[0]["state"], "verified");
    assert_eq!(conns[0]["expires_ms"], 1803513600000u64);
    assert_eq!(
        conns[0]["set"]["target"],
        json!({ "instance": "docs", "team_id": "team-7f3a2c", "version": 4 })
    );
    assert_eq!(conns[0]["set"]["change"], Value::Null);
    // The Spaces key was saved for another binding: replace it, said on the row and the pill.
    assert_eq!(conns[1]["state"], "needs_action");
    assert_eq!(
        conns[1]["action"],
        "The Spaces source changed. Replace the Spaces key."
    );
    assert_eq!(conns[2]["state"], "missing");
    assert_eq!(
        d.attention.as_ref().map(|a| a.text.as_str()),
        Some("The Spaces source changed. Replace the Spaces key.")
    );
    assert_eq!(d_json["checks"][0]["state"], "unavailable");
    assert_eq!(d_json["checks"][0]["note"], "Set the compute token first.");
    assert_eq!(d_json["checks"][0]["facts"][0], json!(["Region", "tor1"]));
    assert_eq!(d_json["checks"][0]["start"], Value::Null);
    assert_eq!(
        d.reads,
        [
            "capability_options",
            "digitalocean_status",
            "digitalocean_verify",
            "digitalocean_spaces_status",
            "digitalocean_spaces_verify",
            "digitalocean_droplet_status",
        ]
    );
    assert_eq!(
        d.writes,
        [
            "instance-put",
            "digitalocean-token-set",
            "digitalocean-spaces-key-set",
            "digitalocean-droplet-token-set",
            "digitalocean-droplet-start",
            "digitalocean-droplet-cancel",
        ]
    );
    // A secret value never appears: the answer holds states, never the probes' other words.
    assert!(!d_json.to_string().contains("connected\""));

    // Ready: the start carries the plan's fingerprint; running: the cancel carries the run.
    let mut f = facts(&r);
    f.probes.insert(
        "digitalocean_droplet_status".into(),
        json!({ "credential": "configured", "can_start": true, "run": null,
                "plan": { "fingerprint": "f".repeat(43) } }),
    );
    let d = serde_json::to_value(drawer(&f, "digitalocean").unwrap()).unwrap();
    assert_eq!(d["checks"][0]["state"], "ready");
    assert_eq!(
        d["checks"][0]["start"]["change"],
        json!({ "plan": "f".repeat(43) })
    );
    f.probes.insert(
        "digitalocean_droplet_status".into(),
        json!({ "credential": "configured", "can_start": false,
                "run": { "id": "a".repeat(32), "finished_ms": null }, "plan": {} }),
    );
    let d = serde_json::to_value(drawer(&f, "digitalocean").unwrap()).unwrap();
    assert_eq!(d["checks"][0]["state"], "running");
    assert_eq!(
        d["checks"][0]["cancel"]["change"],
        json!({ "run": "a".repeat(32) })
    );

    // With runner checks off, the runner check is left out (as the compute token is hidden),
    // and the answer names neither its reads nor its writes.
    let mut off = serde_json::to_value(&r).unwrap();
    off["cloud"]["digitalocean"]
        .as_object_mut()
        .unwrap()
        .remove("droplet_health");
    let off = record(off);
    let d = drawer(&facts(&off), "digitalocean").unwrap();
    assert!(d.checks.is_empty(), "{:?}", d.checks);
    assert!(!d.writes.iter().any(|w| w == "digitalocean-droplet-start"));
    let d_json = serde_json::to_value(&d).unwrap();
    assert_eq!(d_json["connections"][2]["shown"], false);

    // Rows: the record's redirects as rows; the summary at most three, then "+N more".
    let d = drawer(&facts(&r), "redirects").unwrap();
    assert_eq!(d.settings[0].key.as_deref(), Some("host"));
    assert_eq!(d.settings[0].value.as_array().unwrap().len(), 2);
    // A choice's `json` is what the record stores; a row's choice is in its display form.
    let status = &d.settings[0].columns[2];
    assert_eq!(status.choices[1].value, "302");
    assert_eq!(status.choices[1].json, json!(302));
    assert_eq!(d.settings[0].value[1]["status"], "302");
    assert_eq!((d.on_kind, &d.enable), (On::NonEmpty, &Value::Null));
    let d = drawer(&facts(&r), "source").unwrap();
    assert_eq!(
        (d.on_kind, &d.enable),
        (On::State, &json!({ "state": "enabled" }))
    );
    let d = drawer(&facts(&r), "digitalocean").unwrap();
    assert_eq!((d.on_kind, &d.enable), (On::Entry, &json!({})));
    let d = drawer(&facts(&r), "cloud").unwrap();
    assert_eq!(d.danger.also_removes, ["digitalocean"]);
    assert_eq!(d.danger.also_remove_fields, ["cloud.digitalocean"]);
    let row = list(&facts(&r))
        .capabilities
        .into_iter()
        .find(|c| c.name == "redirects")
        .unwrap();
    assert!(row.on && row.declared);
    assert_eq!(
        row.summary,
        "www.docs.example.org → https://docs.example.org/ · old.docs.example.org → https://docs.example.org/archive/"
    );
}

#[test]
fn data_ingest_data_and_email_declare_what_the_console_drew() {
    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    // A record shaped like the stored ones gains no problem.
    let r = recorded();
    assert_eq!(options::problems(&r), Vec::new());
    // And validation finds what it found without the data fields.
    let mut plain = serde_json::to_value(&r).unwrap();
    plain.as_object_mut().unwrap().remove("data");
    assert_eq!(
        record::validate(&r, &[], &rules),
        record::validate(&record(plain), &[], &rules)
    );

    let f = facts(&r);
    let d = serde_json::to_value(drawer(&f, "data-ingest").unwrap()).unwrap();
    assert_eq!(d["settings"], json!([]), "large-file settings are data's");
    let coll = &d["connections"][0];
    assert_eq!(coll["record_path"], "data.ingest.connections");
    let item = |key: &str| {
        coll["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
            .unwrap()
            .clone()
    };
    let cred = |key: &str, id: &str| {
        item(key)["credentials"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(cred("archive", "key")["state"], "saved");
    assert_eq!(
        cred("archive", "key")["set"]["target"],
        json!({ "instance": "docs", "name": "archive", "version": 4, "generation": "g2" })
    );
    assert_eq!(
        cred("archive", "key")["verify"]["args"],
        json!({ "instance": "docs", "connection": "archive" })
    );
    assert_eq!(cred("archive-misc", "key")["state"], "missing");
    assert_eq!(cred("photos", "key")["state"], "needs_action");
    assert_eq!(
        cred("photos", "key")["action"],
        "Scope changed. Replace the key."
    );
    // A compute key only where the listing answers one, for its provider.
    assert_eq!(cred("archive", "scaleway-compute")["shown"], false);
    assert_eq!(cred("photos", "scaleway-compute")["shown"], false);
    let scw = cred("mail", "scaleway-compute");
    assert_eq!(
        (&scw["shown"], &scw["state"]),
        (&json!(true), &json!("needs_action"))
    );
    assert_eq!(
        scw["set"]["target"],
        json!({ "instance": "docs", "name": "mail", "version": 4, "generation": null,
                "fingerprint": "c".repeat(43) })
    );
    // Registering sends no value: its change arrives filled in.
    assert_eq!(scw["set"]["change"], json!({}));
    let doc = cred("photos", "digitalocean-compute");
    assert_eq!(
        (&doc["shown"], &doc["state"]),
        (&json!(true), &json!("missing"))
    );
    // No secret in its slot yet: Set stores the token there and registers it in one write,
    // so nobody opens the Cloudflare dashboard. It sends the value, so no change is filled in.
    assert_eq!(
        doc["set"]["action"],
        "data-ingest-digitalocean-compute-store"
    );
    assert_eq!(doc["set"]["change"], Value::Null);
    assert_eq!(doc["why"], Value::Null);
    // The key is the item's title, not a fact; the Backblaze runner pin and provenance name
    // stay in the item's values for Edit source.
    assert!(
        !item("archive")["facts"]
            .to_string()
            .contains("Backblaze source name")
    );
    assert!(item("archive-misc")["values"]["runtime"].is_object());
    assert_eq!(d["checks"][0]["read"]["op"], "jobs_list");
    assert_eq!(d["attention"]["text"], "2 keys need attention");

    // data: the large-file part, one choice of three. The stored shape (a minted key on a
    // store in its own Worker) is "Pigeon mints the key", and the manual key is not shown.
    let mut f = facts(&r);
    f.probes.insert(
        "data_ingest_multipart_check".into(),
        json!({ "instance": "docs", "available": true, "passed": true, "state": "verified" }),
    );
    let d = serde_json::to_value(drawer(&f, "data").unwrap()).unwrap();
    let multipart = d["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"] == "multipart")
        .unwrap()
        .clone();
    assert_eq!(multipart["kind"], "modes");
    assert_eq!(multipart["value"], "mint");
    assert_eq!(
        multipart["fields"],
        json!(["multipart_mint", "multipart_publisher"])
    );
    let mode = |m: &Value, v: &str| {
        m["choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["value"] == v)
            .unwrap()
            .clone()
    };
    assert_eq!(
        mode(&multipart, "mint")["writes"],
        json!([
            { "path": "multipart_mint", "record_path": "data.multipart_mint", "json": true },
            { "path": "multipart_publisher", "record_path": "data.multipart_publisher", "json": null },
        ])
    );
    assert_eq!(mode(&multipart, "own")["credentials"], json!(["multipart"]));
    // With no key saved, "I provide a key" says to save it first and writes no fingerprint.
    assert_eq!(
        mode(&multipart, "own")["why"],
        "Save the large-file key first."
    );
    assert_eq!(d["connections"][0]["shown"], false);
    assert_eq!(
        d["connections"][0]["set"]["action"],
        "data-multipart-key-set"
    );
    assert!(d["problems"].as_array().unwrap().is_empty());
    // A key saved: its fingerprint, as the check answers it, is what "I provide a key" writes,
    // with the mint switched off: no mode writes both.
    let mut f2 = facts(&r);
    let fp = "b".repeat(64);
    f2.probes.insert(
        "data_ingest_multipart_check".into(),
        json!({ "instance": "docs", "available": true, "state": "saved", "saved_fingerprint": fp }),
    );
    let d = serde_json::to_value(drawer(&f2, "data").unwrap()).unwrap();
    let own = mode(&d["settings"][1], "own");
    assert_eq!(own["why"], Value::Null);
    assert_eq!(
        own["writes"],
        json!([
            { "path": "multipart_mint", "record_path": "data.multipart_mint", "json": null },
            { "path": "multipart_publisher", "record_path": "data.multipart_publisher", "json": fp },
        ])
    );
    for m in d["settings"][1]["choices"].as_array().unwrap() {
        let w = &m["writes"];
        assert!(w[0]["json"] != json!(true) || w[1]["json"].is_null(), "{m}");
    }
    // A record with its own key bound: "I provide a key", the key shown and verified.
    let mut v = serde_json::to_value(recorded()).unwrap();
    v["data"].as_object_mut().unwrap().remove("multipart_mint");
    v["data"]["multipart_publisher"] = json!("c".repeat(64));
    let own_record = record(v);
    let mut f3 = facts(&own_record);
    f3.probes.insert(
        "data_ingest_multipart_check".into(),
        json!({ "instance": "docs", "available": true, "passed": true, "state": "verified",
                "saved_fingerprint": "c".repeat(64) }),
    );
    let d = serde_json::to_value(drawer(&f3, "data").unwrap()).unwrap();
    assert_eq!(d["settings"][1]["value"], "own");
    assert_eq!(
        mode(&d["settings"][1], "own")["writes"][1]["json"],
        json!("c".repeat(64))
    );
    assert_eq!(
        (&d["connections"][0]["shown"], &d["connections"][0]["state"]),
        (&json!(true), &json!("verified"))
    );
    assert!(
        d["problems"].as_array().unwrap().is_empty(),
        "{}",
        d["problems"]
    );
    // Both at once matches no mode; the server refuses it.
    let mut v = serde_json::to_value(recorded()).unwrap();
    v["data"]["multipart_publisher"] = json!("c".repeat(64));
    let both = record(v);
    let d = serde_json::to_value(drawer(&facts(&both), "data").unwrap()).unwrap();
    assert_eq!(d["settings"][1]["value"], Value::Null);
    assert!(
        d["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["path"] == "multipart_mint"),
        "{}",
        d["problems"]
    );
    // Where large-file uploads are not offered, the key is not shown.
    let mut f = facts(&r);
    f.probes.insert(
        "data_ingest_multipart_check".into(),
        json!({ "instance": "docs", "available": false }),
    );
    let d = serde_json::to_value(drawer(&f, "data").unwrap()).unwrap();
    assert_eq!(d["connections"][0]["shown"], false);

    // The rules, each problem at its setting's path.
    let bad = |edit: &dyn Fn(&mut Value)| {
        let mut v = serde_json::to_value(recorded()).unwrap();
        edit(&mut v);
        options::problems(&record(v))
            .into_iter()
            .map(|p| (p.capability, p.path))
            .collect::<Vec<_>>()
    };
    let has = |found: &[(String, String)], c: &str, p: &str| {
        found.iter().any(|(fc, fp)| fc == c && fp == p)
    };
    let found = bad(&|v| v["data"]["ingest"]["connections"]["mail"]["region"] = json!("xx-yyy"));
    assert!(has(&found, "data-ingest", "connections.mail"), "{found:?}");
    let found = bad(&|v| {
        v["data"]["backup"] = json!({ "bucket": "docs-archive-2024",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006" });
        v["jobs"] = json!({ "audit_bucket": "docs-jobs-audit" });
    });
    assert!(
        has(&found, "data-ingest", "connections.archive"),
        "{found:?}"
    );
    let found = bad(&|v| {
        v["data"]["ingest"]["connections"]["archive"]["runtime"] = json!({
            "image": "registry.cloudflare.com/0123456789abcdef0123456789abcdef/pigeon-ingest-runner@sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "revision": "cd5a6eec81cb844ba08b4a45c52c766cbdbb9a5a" })
    });
    assert!(has(&found, "data-ingest", "connections"), "{found:?}");
    let found = bad(&|v| v["data"]["multipart_publisher"] = json!("a".repeat(64)));
    assert!(has(&found, "data", "multipart_mint"), "{found:?}");
    let found = bad(&|v| v["data"]["placement"] = json!("inline"));
    assert!(has(&found, "data", "multipart_mint"), "{found:?}");
    let found = bad(&|v| v["data"]["email"]["addresses"][1]["local"] = json!("hello"));
    assert!(has(&found, "data-email", "addresses.1.local"), "{found:?}");
    let found = bad(&|v| v["data"]["email"]["forward"]["to"] = json!("not an address"));
    assert!(has(&found, "data-email", "forward.to"), "{found:?}");
    // The MCP tools propose through the same checks: an address they add is checked as the
    // drawer's would be.
    let next = pigeon_capabilities::email::with_address(&r, "news", false).unwrap();
    assert!(options::problems(&next).is_empty());
}

#[test]
fn an_undeclared_capability_answers_empty_sections_and_disable() {
    let r = recorded();
    let f = Facts::new(&r);
    let d = drawer(&f, "source").unwrap();
    assert!(!d.declared && d.on);
    assert!(d.settings.is_empty() && d.connections.is_empty() && d.checks.is_empty());
    assert!(d.danger.can_disable);
    assert_eq!(d.danger.effect, "Stops reading the repository's files.");
    assert_eq!(
        d.facts,
        [("Repository".to_string(), "example-org/docs".to_string())]
    );
    let save = d.save.unwrap();
    assert_eq!(
        (save.action.as_str(), &save.target),
        ("instance-put", &json!("docs"))
    );
    assert_eq!(save.change, Value::Null);
    assert_eq!(d.reads, ["capability_options"]);
    assert_eq!(d.writes, ["instance-put"]);
    assert!(drawer(&f, "no-such-capability").is_err());

    // Off, with what it needs said by the server: redirects need a zone; site passkeys need
    // publishing; publishing's Disable also removes site passkeys once they are on.
    let bare = record(json!({ "id": "x", "title": "X", "account": { "kind": "linked" } }));
    let l = list(&Facts::new(&bare));
    let row = |n: &str| l.capabilities.iter().find(|c| c.name == n).unwrap().clone();
    assert!(!row("redirects").on);
    assert!(!row("redirects").can_enable);
    assert_eq!(row("redirects").needs[0].why, "Needs a zone in the record.");
    assert_eq!(
        row("site_passkeys").needs[0].capability.as_deref(),
        Some("publishing")
    );
    assert_eq!(
        row("jobs").needs[0].why,
        "Needs a linked Cloudflare account, for its audit bucket."
    );
    assert!(row("secrets").can_enable, "{:?}", row("secrets"));
    assert!(row("users").read_only && !row("users").can_enable);
    assert_eq!(
        pigeon_capabilities::catalogue::dependents("publishing"),
        ["site_passkeys"]
    );
    assert!(pigeon_capabilities::catalogue::dependents("data").contains(&"data-ingest"));

    // Every capability the console lists today is answered: the profile ones its
    // Capabilities view declares, and every catalogue entry.
    let js = pigeon_capabilities::console::page::ASSETS
        .iter()
        .find(|(path, ..)| path.ends_with("/capabilities.js"))
        .unwrap()
        .2;
    let listed = names();
    for (at, _) in js.match_indices("{ cap: \"") {
        let name = js[at + 8..].split('"').next().unwrap();
        assert!(listed.contains(&name), "{name} is not answered");
        assert!(l.capabilities.iter().any(|c| c.name == name), "{name}");
    }
    for e in pigeon_capabilities::catalogue::CATALOGUE {
        assert!(listed.contains(&e.name), "{}", e.name);
    }
}

#[test]
fn a_remote_declaration_is_checked_as_it_is_read() {
    let sent = serde_json::to_value(DIGITALOCEAN).unwrap();
    assert!(sent.get("rules").is_none(), "rules are never sent");
    let (kept, why) = validate_remote("remote-x", &sent);
    assert!(why.is_empty(), "{why:?}");
    assert_eq!(
        kept.unwrap(),
        serde_json::to_value(Decl::of(&DIGITALOCEAN)).unwrap()
    );

    let (kept, why) = validate_remote("remote-x", &serde_json::to_value(BROKEN).unwrap());
    let kept: Decl = serde_json::from_value(kept.unwrap()).unwrap();
    assert!(
        kept.connections.is_empty() && kept.checks.is_empty(),
        "{kept:?}"
    );
    assert!(why.iter().any(|w| w.contains("no-such-write")), "{why:?}");
    assert!(why.iter().any(|w| w.contains("no_such_read")), "{why:?}");
    assert!(why.iter().any(|w| w.contains("no-such-start")), "{why:?}");
    let (kept, why) = validate_remote("remote-x", &json!({ "on": "sometimes" }));
    assert!(kept.is_none() && why.len() == 1);

    // Through the manifest: an old Worker's has no options and still parses; a new one's is
    // kept, checked, on its Remote.
    let old: pigeon_contract::wire::CapabilityManifest =
        serde_json::from_value(json!({ "name": "old" })).unwrap();
    assert!(old.options.is_none());
    assert!(
        !serde_json::to_value(&old)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("options")
    );
    let mut broken = serde_json::to_value(BROKEN).unwrap();
    broken["connections"][0]["set"] = json!("no-such-write");
    let spec: pigeon_contract::wire::CapabilityManifest =
        serde_json::from_value(json!({ "name": "remote-x", "options": broken })).unwrap();
    let binding = pigeon_capabilities::remote::Binding {
        binding: "REMOTE_X",
        worker: "remote-x",
    };
    let remote = pigeon_capabilities::remote::Remote::new(&binding, spec);
    assert!(!remote.options_dropped().is_empty());
    use pigeon_capabilities::Capability;
    let kept: Decl = serde_json::from_value(remote.options().unwrap()).unwrap();
    assert!(kept.connections.is_empty());

    // A remote capability with a declaration resolves like a local one.
    let r = recorded();
    let mut f = Facts::new(&r);
    f.remote.insert("remote-x".into(), Decl::of(&REDIRECTS));
    assert!(drawer(&f, "remote-x").unwrap().declared);
    let _ = (Choices::From(options::Source::Sites), options_read::LIST);
}

/// Phase 3: display defaults, server-resolved choices, the rules moved into declarations, secret
/// slots as credentials and the re-link row.
#[test]
fn phase_three_settings_resolve_and_validate() {
    let r = recorded();
    let f = facts(&r);

    // A redirect's absent status and keep_path read as their defaults; choosing a default
    // writes the setting absent (`json` null), any other its stored form.
    let d = drawer(&f, "redirects").unwrap();
    let rows = &d.settings[0];
    assert_eq!(rows.value[0]["status"], "301");
    assert_eq!(rows.value[0]["keep_path"], "true");
    assert_eq!(rows.value[1]["keep_path"], "false");
    let keep = &rows.columns[3];
    assert_eq!(keep.choices[0].json, Value::Null);
    assert_eq!(keep.choices[1].json, json!(false));
    assert_eq!(rows.columns[2].choices[0].json, Value::Null);
    // A default written out still reads as its choice.
    let mut v = serde_json::to_value(&r).unwrap();
    v["network"]["redirects"][0]["status"] = json!(301);
    let written = record(v);
    let d = drawer(&facts(&written), "redirects").unwrap();
    assert_eq!(d.settings[0].value[0]["status"], "301");

    // Placement: absent is the catalogue's default, which is written absent.
    let d = drawer(&f, "data").unwrap();
    assert_eq!(d.settings[0].kind, "placement");
    assert_eq!(d.settings[0].value, "own_worker");
    let own = d.settings[0]
        .choices
        .iter()
        .find(|c| c.value == "own_worker")
        .unwrap();
    assert_eq!(own.json, Value::Null);

    // Jobs' audit bucket: the plan's one choice, which adds `jobs_audit` to the change.
    let d = drawer(&f, "jobs").unwrap();
    assert_eq!(d.settings[0].value, "docs-jobs-audit");
    assert_eq!(
        d.settings[0].choices[0].change,
        Some(json!({ "jobs_audit": "reuse" }))
    );
    assert!(options_read::audit_choices(&json!({ "bucket": "b-x", "action": "drop" })).is_empty());

    // Federation: grants as rows, with peers a linked instance may federate with (home).
    let d = drawer(&f, "mcp-federation").unwrap();
    assert_eq!(d.settings[0].kind, "rows");
    let peers: Vec<&str> = d.settings[0].columns[0]
        .choices
        .iter()
        .map(|c| c.value.as_str())
        .collect();
    assert_eq!(peers, ["pigeon.dev"]);
    assert_eq!(d.settings[0].columns[1].choices[0].label, "Ada");

    // The rules moved into declarations name their settings.
    let mut v = serde_json::to_value(&r).unwrap();
    let grant = v["instance"]["mcp-federation"]["federation"][0].clone();
    v["instance"]["mcp-federation"]["federation"] = json!([grant.clone(), grant]);
    v["jobs"]["audit_bucket"] = json!("Not A Bucket");
    let bad = record(v);
    let found = options::problems(&bad);
    let at = |c: &str| {
        found
            .iter()
            .find(|p| p.capability == c)
            .map(|p| p.path.as_str())
    };
    assert_eq!(at("mcp-federation"), Some("federation"), "{found:?}");
    assert_eq!(at("jobs"), Some("audit_bucket"), "{found:?}");
    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    let all = record::validate(&bad, &[], &rules);
    assert_eq!(
        all.iter()
            .filter(|p| p.starts_with("MCP Federation requires distinct"))
            .count(),
        1,
        "{all:?}"
    );
    assert_eq!(
        all.iter()
            .filter(|p| p.starts_with("The audit bucket belongs only to Jobs"))
            .count(),
        1,
        "{all:?}"
    );
    // A declared email pattern, at its row.
    let mut v = serde_json::to_value(&r).unwrap();
    v["data"]["email"]["addresses"][0]["local"] = json!("Bad Address");
    let found = options::problems(&record(v));
    assert!(
        found
            .iter()
            .any(|p| p.capability == "data-email" && p.path == "addresses.0.local"),
        "{found:?}"
    );

    // Secret slots: on home each is a credential in its capability's drawer, set through
    // `secret-set`, its state from `secrets_list`; a link missing the scope adds a re-link row.
    let home = record(
        json!({ "id": "pigeon.dev", "title": "pigeon", "account": { "kind": "home" },
        "zones": ["pigeon.dev"], "repo": { "kind": "artifacts", "namespace": "n", "repo": "r" },
        "ci": { "state": "enabled", "jobs": ["test"] } }),
    );
    let mut f = Facts::new(&home);
    f.slots.insert(
        "ci".into(),
        vec![options_read::SlotD {
            name: "CI_TOKEN".into(),
            scopes: vec!["workers".into()],
        }],
    );
    f.probes.insert(
        "secrets_list".into(),
        json!([{ "name": "CI_TOKEN", "owner": "ci", "purpose": "", "set": true, "modified": null }]),
    );
    f.expiry = json!({ "credentials": [
        { "name": "CI_TOKEN", "expiry": { "kind": "at", "at_ms": 1803513600000u64 } }
    ]});
    f.relink_for = vec!["ci".into()];
    let d = serde_json::to_value(drawer(&f, "ci").unwrap()).unwrap();
    let conns = d["connections"].as_array().unwrap();
    assert_eq!(conns[0]["id"], "CI_TOKEN");
    assert_eq!(conns[0]["state"], "saved");
    assert_eq!(conns[0]["expires_ms"], 1803513600000u64);
    assert_eq!(conns[0]["set"]["action"], "secret-set");
    assert_eq!(conns[0]["set"]["target"], "CI_TOKEN");
    assert_eq!(conns[1]["state"], "needs_action");
    assert_eq!(conns[1]["action"], "Re-link to allow CI");
    assert!(
        d["reads"]
            .as_array()
            .unwrap()
            .contains(&json!("secrets_list"))
    );
    assert!(
        d["writes"]
            .as_array()
            .unwrap()
            .contains(&json!("secret-set"))
    );
}

#[test]
fn follow_up_kinds_attention_and_visitors() {
    let r = recorded();
    let f = facts(&r);

    // Federation's read tools: several of `federation::READS`, a multi-choice; the record's
    // array shows as the choices' values.
    let d = drawer(&f, "mcp-federation").unwrap();
    let tools = d.settings[0]
        .columns
        .iter()
        .find(|c| c.path == "tools")
        .unwrap();
    assert_eq!(tools.kind, "multi");
    let offered: Vec<&str> = tools.choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(offered, pigeon_capabilities::federation::READS);
    assert_eq!(
        d.settings[0].value[0]["tools"],
        json!(["digitalocean_droplet_status"])
    );
    assert!(d.problems.is_empty(), "{:?}", d.problems);
    // A tool that is no read: refused by federation's rule; none at all: required.
    let mut v = serde_json::to_value(&r).unwrap();
    v["instance"]["mcp-federation"]["federation"][0]["tools"] = json!(["site_rollback"]);
    assert!(
        options::problems(&record(v))
            .iter()
            .any(|p| p.capability == "mcp-federation")
    );

    // Jobs on a linked instance with no audit bucket: an attention, not a problem.
    let mut v = serde_json::to_value(&r).unwrap();
    v["jobs"] = json!({});
    let unset = record(v);
    assert!(options::problems(&unset).is_empty());
    let f2 = facts(&unset);
    let d = drawer(&f2, "jobs").unwrap();
    assert!(d.problems.is_empty());
    assert_eq!(
        d.attention.as_ref().map(|a| a.text.as_str()),
        Some("Audit setup required")
    );
    let row = list(&f2)
        .capabilities
        .into_iter()
        .find(|c| c.name == "jobs")
        .unwrap();
    assert_eq!(
        row.attention.map(|a| a.text),
        Some("Audit setup required".to_string())
    );
    // With its bucket, none.
    assert_eq!(drawer(&f, "jobs").unwrap().attention, None);

    // On home, the audit bucket does not apply: not shown, nothing offered, and why.
    let home = record(
        json!({ "id": "pigeon.dev", "title": "pigeon", "account": { "kind": "home" },
                              "jobs": {} }),
    );
    let mut f3 = Facts::new(&home);
    f3.inapplicable.push("jobs_audit_buckets".into());
    f3.unavailable.insert(
        "jobs_audit_buckets".into(),
        "Only a linked instance has a Jobs audit bucket.".into(),
    );
    let d = drawer(&f3, "jobs").unwrap();
    assert!(!d.settings[0].shown);
    assert!(d.settings[0].choices.is_empty());
    assert_eq!(
        d.settings[0].unavailable.as_deref(),
        Some("Only a linked instance has a Jobs audit bucket.")
    );
    assert_eq!(d.attention, None);
    // Where the plan answered nothing on a linked instance, the setting says why instead.
    let mut f4 = facts(&unset);
    f4.sources.insert("jobs_audit_buckets".into(), Vec::new());
    f4.unavailable.insert(
        "jobs_audit_buckets".into(),
        "Nothing to choose: the link lacks R2.".into(),
    );
    let d = drawer(&f4, "jobs").unwrap();
    assert!(d.settings[0].shown && d.settings[0].choices.is_empty());
    assert!(d.settings[0].unavailable.is_some());

    // site_passkeys: one Visitors check for each gated site's hostname, loaded as it opens.
    let mut f5 = facts(&r);
    f5.probes.insert(
        "app_site_hosts".into(),
        json!({ "hosts": [ { "host": "docs.example.dev", "site": "docs" },
                           { "host": "beta.example.dev", "site": "docs" } ] }),
    );
    let d = serde_json::to_value(drawer(&f5, "site_passkeys").unwrap()).unwrap();
    let checks = d["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["kind"], "read");
    assert_eq!(checks[0]["label"], "Visitors of docs.example.dev");
    assert_eq!(checks[0]["auto"], true);
    assert_eq!(
        checks[1]["read"],
        json!({ "op": "app_site_visitors",
                "args": { "instance": "docs", "site": "docs", "host": "beta.example.dev" } })
    );
    for op in ["app_site_hosts", "app_site_visitors"] {
        assert!(d["reads"].as_array().unwrap().contains(&json!(op)), "{op}");
    }
    // A remote declaration with an each check naming an unknown read loses it.
    let sent = json!({ "on": "entry", "checks": [
        { "kind": "each", "id": "v", "label": "V", "list": "app_site_hosts", "items": "hosts",
          "tool": "no_such_read", "keys": ["host"] } ] });
    let (kept, why) = validate_remote("x", &sent);
    assert_eq!(kept.unwrap()["checks"], json!([]));
    assert!(why.iter().any(|w| w.contains("no_such_read")), "{why:?}");
}

// ---- phase 7: the platform's settings, saved through their own writes ----

/// The home instance, as the phase-7 fixtures were recorded from.
fn home() -> Instance {
    record(json!({
        "id": "home", "title": "Pigeon Platform", "version": 12,
        "account": { "kind": "home" }, "zones": ["platform.example.dev"],
    }))
}

/// What the saved groups' reads answer on home: the console's recorded `ai_agents_models` and
/// `ai_agents_config`, and landing approval on.
fn home_facts(r: &Instance) -> Facts<'_> {
    let mut f = Facts::new(r);
    let models = fixture("ai_agents_models.json");
    f.sources
        .insert("models".into(), options_read::model_choices(&models));
    f.probes.insert("ai_agents_models".into(), models);
    f.probes
        .insert("ai_agents_config".into(), fixture("ai_agents_config.json"));
    f.probes.insert(
        "app_land_approval".into(),
        json!({ "on": true, "by": "Ada", "at": 1795900000000u64 }),
    );
    f
}

#[test]
fn platform_settings_save_through_their_own_writes() {
    let h = home();
    let f = home_facts(&h);

    // Model defaults: each slot's value from the read, its choices from the catalog; the save
    // is `model-defaults` with its fixed target, and the paths make a `{set}` change.
    let d = serde_json::to_value(drawer(&f, "models").unwrap()).unwrap();
    assert_eq!(d["declared"], true);
    assert_eq!(d["settings"], json!([]));
    assert_eq!(d["connections"], json!([]));
    let g = &d["saves"][0];
    assert_eq!(g["id"], "defaults");
    assert_eq!(g["into"], "change");
    assert_eq!(
        g["save"],
        json!({ "action": "model-defaults", "title": "Set model defaults", "destructive": false,
                "target": "models", "change": null })
    );
    assert_eq!(g["settings"][0]["path"], "set.planner");
    assert_eq!(g["settings"][0]["record_path"], "");
    assert_eq!(g["settings"][0]["value"], "anthropic/claude-opus-5-5");
    assert_eq!(g["settings"][4]["value"], Value::Null, "integrate: unset");
    assert_eq!(g["settings"][5]["value"], "cf-anthropic/claude-sonnet-5-5");
    let choices: Vec<&str> = g["settings"][0]["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["value"].as_str().unwrap())
        .collect();
    for c in [
        "anthropic",
        "anthropic/claude-haiku-5-5",
        "cf-openai/gpt-6-luna",
        "workers-ai",
    ] {
        assert!(choices.contains(&c), "{c}: {choices:?}");
    }
    assert!(
        d["reads"]
            .as_array()
            .unwrap()
            .contains(&json!("ai_agents_models"))
    );
    assert!(
        d["writes"]
            .as_array()
            .unwrap()
            .contains(&json!("model-defaults"))
    );
    // What the client sends from a changed slot passes the write's own check.
    let a = action("model-defaults").unwrap();
    assert!(
        a.change(&json!({ "set": { "planner_docs": "openai" } }), Step::Begin)
            .is_ok()
    );

    // AI agent limits: whole numbers, edited as text, sent as numbers.
    let d = serde_json::to_value(drawer(&f, "ai-agents").unwrap()).unwrap();
    let g = &d["saves"][0];
    assert_eq!(g["into"], "numbers");
    assert_eq!(g["save"]["action"], "agents-config");
    assert_eq!(g["save"]["target"], "limits");
    assert_eq!(g["settings"][0]["path"], "max_live_runs");
    assert_eq!(g["settings"][0]["value"], "8");
    assert_eq!(g["settings"][0]["kind"], "text");
    assert!(g["settings"][0]["pattern"].is_string());
    let a = action("agents-config").unwrap();
    assert!(
        a.change(&json!({ "max_live_runs": 12 }), Step::Begin)
            .is_ok()
    );

    // Landing approval: one toggle, saved as the Switch target.
    let d = serde_json::to_value(drawer(&f, "land").unwrap()).unwrap();
    let g = &d["saves"][0];
    assert_eq!(g["into"], "target");
    assert_eq!(g["settings"][0]["kind"], "toggle");
    assert_eq!(g["settings"][0]["value"], true);
    assert_eq!(g["save"]["action"], "land-approval");
    assert_eq!(g["save"]["target"], "on");
    assert_eq!(g["save"]["change"], Value::Null);
    let a = action("land-approval").unwrap();
    assert!(a.target(&json!("off")).is_ok() && a.change(&Value::Null, Step::Begin).is_ok());
    assert!(
        d["reads"]
            .as_array()
            .unwrap()
            .contains(&json!("app_land_approval"))
    );
    assert!(
        d["writes"]
            .as_array()
            .unwrap()
            .contains(&json!("land-approval"))
    );
    // Never a secret: the land read's person is not in the answer.
    assert!(!d.to_string().contains("Ada"));

    // A read that failed: the group says so and offers no save.
    let mut f = home_facts(&h);
    f.probes.remove("ai_agents_config");
    let d = serde_json::to_value(drawer(&f, "ai-agents").unwrap()).unwrap();
    assert_eq!(d["saves"][0]["save"], Value::Null);
    assert_eq!(
        d["saves"][0]["unavailable"],
        "Concurrency caps could not be read."
    );
    assert_eq!(d["saves"][0]["settings"][0]["value"], Value::Null);
    assert!(
        !d["writes"]
            .as_array()
            .unwrap()
            .contains(&json!("agents-config"))
    );

    // Off home, the home-only groups are left out, and their reads and writes too.
    let r = recorded();
    let f = facts(&r);
    for name in ["models", "ai-agents", "land"] {
        let d = serde_json::to_value(drawer(&f, name).unwrap()).unwrap();
        assert!(d.get("saves").is_none(), "{name}");
        assert!(
            !d["writes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().is_some_and(|w| [
                    "model-defaults",
                    "agents-config",
                    "land-approval"
                ]
                .contains(&w)))
        );
    }
    // Nothing in a record: validation finds no problem from them, on home or elsewhere.
    assert!(options::problems(&home()).is_empty());
}

#[test]
fn a_settings_field_no_declaration_names_is_refused_at_its_path() {
    use pigeon_capabilities::ingest::NAME as INGEST;
    // Each capability holds the fields its declaration names, and those it keeps.
    assert!(options::named_fields("digitalocean").contains(&"team_id"));
    assert!(options::named_fields("data").contains(&"multipart_mint"));
    for f in ["connections", "source_generations", "backblaze", "scaleway"] {
        assert!(options::named_fields(INGEST).contains(&f), "{f}");
    }
    // A capability with no declaration holds only its placement.
    assert_eq!(options::named_fields("secrets"), ["placement"]);

    let mut v = serde_json::to_value(docs()).unwrap();
    v["capabilities"] = json!({
        "secrets": { "audit_bucket": "docs-audit", "team_id": "t" },
        "jobs": { "audit_bucket": "docs-jobs-audit", "droplet_health": true },
    });
    let found = options::misplaced(&record(v));
    let at: Vec<(&str, &str)> = found
        .iter()
        .map(|p| (p.capability.as_str(), p.path.as_str()))
        .collect();
    assert_eq!(
        at,
        [
            ("jobs", "droplet_health"),
            ("secrets", "audit_bucket"),
            ("secrets", "team_id"),
        ],
        "{found:?}"
    );
    assert_eq!(
        found[0].message,
        "The capability \"jobs\" does not accept Droplet health checks."
    );
    // The stored shape, with every field on its own capability, has none.
    assert_eq!(options::misplaced(&recorded()), Vec::new());
}

#[test]
fn an_owning_account_key_shows_its_slot_and_a_movable_one_offers_the_owning_account() {
    use pigeon_capabilities::ingest::connections::may_use_owning_account;
    let generation = "kq3V0rZ8yX1bN4mT7cW2eH5jL9pA6sD0fG3hK8uQ1oE";
    let mut v = serde_json::to_value(recorded()).unwrap();
    v["data"]["ingest"]["source_generations"] =
        json!({ "mail": "Zt6Yb2Nc8Vd4Xe0Wf7Ug3Th9Si5Rj1Qk6Pl2Om8Nn4M" });
    let r = record(v);
    // Staged, it is the owning account's; the others may move there. Home has none.
    assert!(!may_use_owning_account(&r, "mail"));
    assert!(may_use_owning_account(&r, "archive"));
    let mut home = serde_json::to_value(&r).unwrap();
    home["account"] = json!({ "kind": "home" });
    assert!(!may_use_owning_account(&record(home), "archive"));
    assert_eq!(options::problems(&r), Vec::new());

    let mut f = facts(&r);
    f.probes.insert(
        "data_ingest_connections".into(),
        json!({ "instance": "docs", "version": 4, "connections": [
            { "name": "archive", "state": "configured", "generation": "g2", "reseal_pending": false,
              "owning_account_generation": generation },
            { "name": "mail", "state": "owning_account", "generation": "Zt6Y", "slot": "INGEST_SRC_0123" },
        ]}),
    );
    let d = serde_json::to_value(drawer(&f, "data-ingest").unwrap()).unwrap();
    let key = |item: &str| {
        d["connections"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == item)
            .unwrap()["credentials"][0]
            .clone()
    };
    let mail = key("mail");
    assert_eq!(mail["state"], "saved");
    assert!(mail["held"].as_str().unwrap().contains("INGEST_SRC_0123"));
    // Held in the owning account, it is still set from the console: the write checks the key
    // and stores it in that slot.
    assert_eq!(mail["set"]["action"], "data-ingest-connection-key-set");
    assert_eq!(mail["set"]["target"]["generation"], "Zt6Y");
    assert_eq!(mail["why"], Value::Null);
    assert!(mail.get("offers").is_none(), "{mail}");
    assert_eq!(mail["verify"]["op"], "data_ingest_connection_verify");

    let archive = key("archive");
    assert!(archive.get("held").is_none());
    assert!(archive["set"].is_object());
    assert_eq!(
        archive["offers"],
        json!([{ "id": "owning-account", "label": "Use owning account",
                 "hint": archive["offers"][0]["hint"],
                 "writes": [{ "path": "source_generations.archive",
                              "record_path": "data.ingest.source_generations.archive",
                              "json": generation }] }])
    );
    // The offer is a record change, saved through the drawer's own write.
    assert_eq!(d["save"]["action"], "instance-put");
}

#[test]
fn a_lookup_that_ran_out_of_time_answers_its_own_row_and_not_the_list() {
    // The lookups run at once, each boxed well under the console's deadline.
    const { assert!(options_read::LOOKUP_MS * 2 < pigeon_capabilities::console::READ_MS) };
    let r = recorded();
    let mut f = facts(&r);
    // DigitalOcean's status read did not answer in time: its row says so, and the list still
    // answers every capability, the others resolved as before.
    f.probes.remove("digitalocean_status");
    f.late.push("digitalocean_status".into());
    let l = list(&f);
    let row = |name: &str| l.capabilities.iter().find(|c| c.name == name).unwrap();
    let late = row("digitalocean");
    assert!(late.on && late.declared);
    assert_eq!(
        late.attention
            .as_ref()
            .map(|a| (a.tone.as_str(), a.text.as_str())),
        Some(("warn", options_read::LATE))
    );
    assert_ne!(
        row("redirects").attention.as_ref().map(|a| a.text.as_str()),
        Some(options_read::LATE)
    );
    assert_eq!(l.capabilities.len(), list(&facts(&r)).capabilities.len());
    // A problem in the record still comes first: being late never hides one.
    let mut bad = serde_json::to_value(&r).unwrap();
    bad["cloud"]["digitalocean"]["team_id"] = json!("not a team id!");
    let bad = record(bad);
    let mut f = facts(&bad);
    f.late.push("digitalocean_status".into());
    let l = list(&f);
    let row = l
        .capabilities
        .iter()
        .find(|c| c.name == "digitalocean")
        .unwrap();
    assert_eq!(
        row.attention.as_ref().map(|a| a.tone.as_str()),
        Some("danger")
    );
}

/// A probe that did not answer leaves every credential it decides "unknown" with nothing to
/// write, never "Not set" with a Set that would mislead.
#[test]
fn an_unanswered_connections_probe_says_couldnt_check() {
    let r = recorded();
    let mut f = facts(&r);
    f.probes.remove("data_ingest_connections");
    f.late.push("data_ingest_connections".into());
    let d = serde_json::to_value(drawer(&f, "data-ingest").unwrap()).unwrap();
    for item in d["connections"][0]["items"].as_array().unwrap() {
        for c in item["credentials"].as_array().unwrap() {
            assert_eq!(c["state"], "unknown", "{c}");
            assert_eq!(c["set"], Value::Null, "{c}");
        }
    }
}

/// The names in shell.js's static `const <list> = Object.freeze([...])`.
fn shell_list(list: &str) -> Vec<String> {
    let shell = include_str!("../../src/capabilities/src/console/web/shell.js");
    let at = shell
        .find(&format!("const {list} = Object.freeze(["))
        .unwrap_or_else(|| panic!("{list} not in shell.js"));
    let rest = &shell[at..];
    let body = &rest[rest.find('[').unwrap()..rest.find("]);").unwrap()];
    body.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// Every write (`set.action`, `save.action`) and read (`verify.op`) inside a drawer answer.
fn named_in(v: &Value, writes: &mut Vec<String>, reads: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                match k.as_str() {
                    "set" | "save" => {
                        if let Some(a) = x["action"].as_str() {
                            writes.push(a.to_string());
                        }
                    }
                    "verify" => {
                        if let Some(op) = x["op"].as_str() {
                            reads.push(op.to_string());
                        }
                    }
                    _ => {}
                }
                named_in(x, writes, reads);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| named_in(x, writes, reads)),
        _ => {}
    }
}

/// Every write a drawer offers (each credential's Set, a compute key's store-and-register while
/// its slot is empty, each Save) and every read (Verify) is one the console allows: in the
/// answer's own `writes`/`reads` or the shell's static lists. A write in neither was a Set the
/// console dropped without a word (a DigitalOcean or Scaleway compute key not stored yet).
#[test]
fn every_drawer_action_is_declared_or_static() {
    let static_writes = shell_list("WRITES");
    let static_reads = shell_list("READS");
    // The recorded record, and one where both compute keys' slots are empty.
    let r = recorded();
    let mut empty = facts(&r);
    if let Some(rows) = empty.probes.get_mut("data_ingest_connections") {
        for row in rows["connections"].as_array_mut().unwrap() {
            if row["compute"].is_object() {
                row["compute"]["fingerprint"] = Value::Null;
            }
        }
    }
    let h = home();
    let mut stores = Vec::new();
    for f in [facts(&r), empty, home_facts(&h)] {
        for name in names() {
            let Ok(d) = drawer(&f, name) else {
                continue;
            };
            let d = serde_json::to_value(d).unwrap();
            let (mut writes, mut reads) = (Vec::new(), Vec::new());
            named_in(&d, &mut writes, &mut reads);
            let declared = |list: &str, n: &String| {
                d[list]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|x| x.as_str() == Some(n.as_str()))
            };
            for w in &writes {
                assert!(
                    declared("writes", w) || static_writes.contains(w),
                    "{name}: the write {w} is offered but not declared"
                );
                assert!(action(w).is_some(), "{name}: {w} is not a write action");
            }
            for op in &reads {
                assert!(
                    declared("reads", op) || static_reads.contains(op),
                    "{name}: the read {op} is offered but not declared"
                );
            }
            stores.extend(writes.into_iter().filter(|w| w.ends_with("-compute-store")));
        }
    }
    // Both compute stores were offered (and so checked above).
    for store in [
        "data-ingest-digitalocean-compute-store",
        "data-ingest-scaleway-compute-store",
    ] {
        assert!(stores.iter().any(|w| w == store), "{store} never offered");
    }
}

/// Every credential's Set reaches a write (docs/plans/console-approvals-home.md, "Why": a Set
/// for the DigitalOcean compute key once did nothing). Each declared credential's `set`, and the
/// store-and-register write that stands in for a compute key's, is a `write::ACTIONS` row whose
/// capability lists it in its `WRITES`, the ids its `write_check`, `write_probe` and
/// `write_make` handle (any other is refused there, never made as another write). Pure.
#[test]
fn every_credential_set_has_a_write_that_handles_it() {
    use pigeon_capabilities::console::write::{ACTIONS, Handler, action};
    use pigeon_capabilities::{digitalocean, ingest, linked, secrets};

    let handled = |cap: &str| -> Option<&'static [&'static str]> {
        Some(match cap {
            ingest::NAME => ingest::WRITES,
            digitalocean::NAME => digitalocean::WRITES,
            "linked" => linked::WRITES,
            "secrets" => secrets::WRITES,
            _ => return None,
        })
    };
    // A compute key with no secret in its slot yet is set by its store write.
    let stands_in = |set: &str| {
        if set == ingest::scaleway_compute::SET {
            Some(ingest::scaleway_compute::STORE)
        } else if set == ingest::digitalocean_compute::SET {
            Some(ingest::digitalocean_compute::STORE)
        } else {
            None
        }
    };
    let mut seen = 0;
    for (name, options) in DECLARED {
        let credentials = options.connections.iter().flat_map(|c| match c {
            Connection::Credential(c) => std::slice::from_ref(c),
            Connection::Collection { credentials, .. } => credentials,
            _ => &[],
        });
        for c in credentials {
            for set in std::iter::once(c.set).chain(stands_in(c.set)) {
                seen += 1;
                let a = action(set).unwrap_or_else(|| {
                    panic!("{name}'s credential {} sets with {set}, not a write", c.id)
                });
                let Handler::Capability(cap) = a.handler else {
                    panic!("{name}'s credential {} sets with {set}, a tool", c.id);
                };
                let writes = handled(cap).unwrap_or_else(|| {
                    panic!("{set} is handled by {cap}, which lists no WRITES here")
                });
                assert!(
                    writes.contains(&set),
                    "{name}'s credential {} sets with {set}, which {cap} does not handle",
                    c.id
                );
            }
        }
    }
    assert!(seen >= 8, "{seen}");
    // And the other way: every write routed to these capabilities is one they handle.
    for a in ACTIONS {
        if let Handler::Capability(cap) = a.handler
            && let Some(writes) = handled(cap)
        {
            assert!(
                writes.contains(&a.id),
                "{} is routed to {cap}, which refuses it",
                a.id
            );
        }
    }
}
