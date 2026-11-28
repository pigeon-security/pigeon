//! Capability options (docs/plans/capability-options.md): every declaration in `DECLARED` names
//! real reads, writes and record paths; validation finds what a declaration says; the resolver
//! answers a capability with no declaration (empty sections, Disable), lists every capability
//! the console lists, and its answers have exactly the fields of the console's recorded
//! fixtures; a remote Worker's declaration is checked as it is read.

use std::collections::BTreeMap;

use pigeon_capabilities::console::ops::read_keys;
use pigeon_capabilities::console::options::{
    self, Check, Choices, Connection, Credential, DECLARED, Input, Kind, On, Options, Pattern,
    Probe, Setting, State, Summary, choice, mono, optional_mono, text, toggle,
};
use pigeon_capabilities::console::options_read::{
    self, Decl, Facts, drawer, list, names, validate_remote,
};
use pigeon_capabilities::console::write::action;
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
    let probe = match s.kind {
        Kind::Toggle => json!(true),
        Kind::List { .. } => json!(["x"]),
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
    for read in std::iter::once(c.status.tool).chain(c.verify) {
        if !instance_read(read) {
            out.push(format!(
                "{name}: credential {} read {read} is not a console read taking instance",
                c.id
            ));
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

fn team_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn region(s: &str) -> bool {
    s.len() == 4
        && s[..3].bytes().all(|b| b.is_ascii_lowercase())
        && s.as_bytes()[3].is_ascii_digit()
}
fn bucket(s: &str) -> bool {
    (3..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn no_space(s: &str) -> bool {
    !s.chars().any(char::is_whitespace)
}
fn host(s: &str) -> bool {
    s.contains('.')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_uppercase())
}
fn https(s: &str) -> bool {
    s.starts_with("https://") && !s.contains(['?', '#'])
}

const TEAM_ID: Pattern = Pattern {
    regex: "^[A-Za-z0-9_-]{1,128}$",
    check: team_id,
};
const REGION: Pattern = Pattern {
    regex: "^[a-z]{3}[0-9]$",
    check: region,
};
const BUCKET: Pattern = Pattern {
    regex: "^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$",
    check: bucket,
};
const PREFIX: Pattern = Pattern {
    regex: "^[^\\s]*$",
    check: no_space,
};
const CONNECTED: &[(&str, State)] = &[
    ("connected", State::Verified),
    ("unverified", State::Saved),
    ("missing", State::Missing),
];
const CONFIGURED: &[(&str, State)] = &[
    ("configured", State::Saved),
    ("unverified", State::NeedsAction("Verify the token again.")),
    ("missing", State::Missing),
];

/// `digitalocean`, as the plan declares it.
const DIGITALOCEAN: Options = Options {
    on: On::Entry,
    effect: "Removes the DigitalOcean settings; stored tokens and keys stay until removed in \
             Access › Secrets.",
    summary: &[
        Summary::Value { path: "team_id" },
        Summary::Value {
            path: "spaces.region",
        },
    ],
    settings: &[
        Setting {
            kind: Kind::Text {
                mono: true,
                pattern: Some(TEAM_ID),
                max: 128,
            },
            ..mono("team_id", "DigitalOcean team ID", TEAM_ID)
        },
        optional_mono("spaces.region", "Spaces region", REGION),
        optional_mono("spaces.bucket", "Spaces bucket", BUCKET),
        optional_mono("spaces.prefix", "Spaces prefix", PREFIX),
        toggle("droplet_health", "Droplet runner checks"),
    ],
    connections: &[
        Connection::Credential(Credential {
            id: "token",
            label: "API token",
            scope: "account:read",
            input: Input::Single,
            shown_if: None,
            status: Probe {
                tool: "digitalocean_status",
                at: "state",
                states: CONNECTED,
            },
            set: "digitalocean-token-set",
            verify: Some("digitalocean_verify"),
        }),
        Connection::Credential(Credential {
            id: "spaces",
            label: "Spaces key",
            scope: "read-only, this bucket",
            input: Input::Pair {
                sep: ":",
                first: "Access key",
                second: "Secret key",
            },
            shown_if: Some("spaces.bucket"),
            status: Probe {
                tool: "digitalocean_spaces_status",
                at: "state",
                states: CONNECTED,
            },
            set: "digitalocean-spaces-key-set",
            verify: Some("digitalocean_spaces_verify"),
        }),
        Connection::Credential(Credential {
            id: "compute",
            label: "Compute token",
            scope: "droplet create, read, delete; tag create",
            input: Input::Single,
            shown_if: Some("droplet_health"),
            status: Probe {
                tool: "digitalocean_droplet_status",
                at: "credential",
                states: CONFIGURED,
            },
            set: "digitalocean-droplet-token-set",
            verify: None,
        }),
    ],
    checks: &[Check::Planned {
        id: "runner",
        label: "Runner check",
        status: "digitalocean_droplet_status",
        start: "digitalocean-droplet-start",
        cancel: Some("digitalocean-droplet-cancel"),
        facts: &[
            ("Region", "plan.region"),
            ("Size", "plan.size"),
            ("Runtime limit", "plan.max_minutes"),
            ("Estimated cost", "plan.estimated_usd"),
        ],
    }],
    rules: &[],
};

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
    connections: &[Connection::Credential(Credential {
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
    })],
    checks: &[Check::Planned {
        id: "c",
        label: "C",
        status: "digitalocean_droplet_status",
        start: "no-such-start",
        cancel: None,
        facts: &[],
    }],
    rules: &[],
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
    // A plain record gains no problem from the declarations.
    {
        for r in [
            docs(),
            record(json!({ "id": "x", "title": "X", "account": { "kind": "linked" } })),
        ] {
            assert_eq!(options::problems(&r), Vec::new());
            let rules = Rules {
                platform_zone: "pigeon.dev",
                reserved_labels: &[],
                reserved_workers: &[],
                platform_worker: "pigeon-platform",
            };
            // Validation adds nothing of its own: what it finds is what it found before.
            assert!(
                !record::validate(&r, &[], &rules)
                    .iter()
                    .any(|p| p.contains("is required") || p.contains("is not valid"))
            );
        }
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
            { "name": "archive", "state": "configured", "generation": "g2", "reseal_pending": false },
            { "name": "archive-misc", "state": "missing", "generation": null, "reseal_pending": false },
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
        json!({ "instance": "docs", "available": true, "passed": true }),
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
        vec![options::ChoiceAnswer {
            value: "p-7f3a2c".into(),
            label: "Ada".into(),
            json: json!("p-7f3a2c"),
            change: None,
        }],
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
            assert!(checked.contains(&name), "{file} is not checked");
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
    assert_eq!(conns[1]["state"], "saved");
    assert_eq!(conns[2]["state"], "missing");
    assert_eq!(
        d.attention.as_ref().map(|a| a.text.as_str()),
        Some("Compute token missing")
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
    assert_eq!(doc["set"], Value::Null);
    assert!(
        doc["why"]
            .as_str()
            .unwrap()
            .contains("DATA_INGEST_DO_DOCS_1")
    );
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

    // data: the large-file part.
    let d = serde_json::to_value(drawer(&f, "data").unwrap()).unwrap();
    let paths: Vec<&str> = d["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"multipart_mint") && paths.contains(&"multipart_publisher"));
    assert_eq!(d["connections"][0]["state"], "verified");
    assert_eq!(
        d["connections"][0]["set"]["action"],
        "data-multipart-key-set"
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
