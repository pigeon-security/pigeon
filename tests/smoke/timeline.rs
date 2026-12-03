//! The console timeline (docs/plans/console-timeline.md): `timeline_list` and
//! `timeline_summary`, their registration, their place on `/app/op` and their fixtures.

use std::collections::BTreeMap;

use pigeon_capabilities::console::ops::{allowed, read_keys};
use pigeon_capabilities::console::write::{Step, action};
use pigeon_capabilities::membership::{Access, OWN_TOOLS, Role};
use pigeon_capabilities::timeline::{
    self, CostScope, LIST, Query, Row, SUMMARY, add_actions, agent_rows, attach, ci_landing,
    cost_range, cost_summary, day_ms, day_of, days_between, decided_from_recent, decided_rows,
    decode_cursor, encode_cursor, ingest_plan_actions, ingest_rows, landing_rows, newest_run, page,
    pending_rows, range_bounds, release_rows, spaces, split_pinned, summary_groups, tone,
};
use serde_json::{Value, json};

/// Both tools are registered with their arguments, read by `/app/op` with exactly those, and ask
/// membership themselves; the recorded answers have the contract's top-level fields.
#[test]
fn timeline_tools_are_registered_and_read_by_the_console() {
    let tools = timeline::tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
    assert_eq!(names, [LIST, SUMMARY]);
    for t in &tools {
        let props: Vec<&str> = t.input_schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut keys = read_keys(t.name).unwrap().to_vec();
        keys.sort_unstable();
        let mut props = props;
        props.sort_unstable();
        assert_eq!(
            props, keys,
            "{}: /app/op takes exactly its arguments",
            t.name
        );
        assert!(OWN_TOOLS.contains(&t.name), "{}", t.name);
    }
    assert!(allowed(
        LIST,
        &json!({ "from_ms": 1, "to_ms": 2, "groups": ["sites"], "limit": 50 })
    ));
    assert!(allowed(
        SUMMARY,
        &json!({ "instance": "home", "range": "7d" })
    ));
    assert!(!allowed(SUMMARY, &json!({ "range": "7d", "set": 1 })));

    let fixture = |name: &str| -> Value {
        let path = format!(
            "{}/src/console/web/fixtures/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    };
    let list = fixture(LIST);
    for key in [
        "from_ms",
        "to_ms",
        "instances",
        "pinned",
        "rows",
        "cursor",
        "unavailable",
    ] {
        assert!(list.get(key).is_some(), "timeline_list: {key}");
    }
    let summary = fixture(SUMMARY);
    for group in timeline::GROUPS {
        assert!(summary["groups"][group]["count"].is_u64(), "{group}");
    }
}

// ---- The adapters and folding (T3) ----

const H: i64 = 3_600_000;
const T0: i64 = 1_796_000_000_000;

/// A made-up person: operator on `home` and `notes`, viewer on `docs`; `secret` exists but is
/// not theirs.
fn access() -> Access {
    Access {
        person: "u-sample".into(),
        admin: false,
        roles: BTreeMap::from([
            ("home".into(), Role::Operator),
            ("notes".into(), Role::Operator),
            ("docs".into(), Role::Viewer),
        ]),
        home: Some("home".into()),
        instances: ["docs", "home", "notes", "secret"]
            .map(String::from)
            .to_vec(),
    }
}

fn job(
    id: &str,
    kind: &str,
    continues: Option<&str>,
    state: &str,
    start: i64,
    end: Option<i64>,
) -> Value {
    json!({
        "id": id, "kind": kind, "dry_run": false, "continues": continues,
        "provider": "cloudflare", "machine": "container", "region": null,
        "subject": "sample-bucket/photos", "state": state, "label": "Done",
        "provider_state": null, "outcome": null,
        "progress": { "files_done": 1200, "files_listed": 1500, "bytes_done": 3_100_000_000_u64,
                      "bytes_listed": 4_000_000_000_u64, "listing_complete": true, "percent": 80 },
        "estimated_usd": 0.5, "audit_status": null, "started_ms": start, "ended_ms": end,
        "revision": null,
    })
}

#[test]
fn timeline_folds_a_continuation_chain_into_the_run_it_continues() {
    let answer = json!({ "instance": "notes", "jobs": [
        job("run-c", "failed_pickup", Some("run-b"), "done", T0 + 4 * H, Some(T0 + 5 * H)),
        job("run-x", "copy", None, "running", T0 + 6 * H, None),
        job("run-b", "continuation", Some("run-a"), "stopped", T0 + 2 * H, Some(T0 + 3 * H)),
        job("run-a", "copy", None, "failed", T0, Some(T0 + H)),
        // A continuation of a run that is not listed stands alone.
        job("run-z", "continuation", Some("run-gone"), "done", T0, Some(T0 + H)),
        json!({ "id": "chk-1", "kind": "runner_check", "state": "done", "started_ms": T0 }),
    ]});
    let rows = ingest_rows("notes", &answer);
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["ingest:run-a", "ingest:run-x", "ingest:run-z"]);
    let a = &rows[0];
    assert_eq!(
        (a.group, a.kind, a.instance.as_str()),
        ("data", "ingest", "notes")
    );
    let kids: Vec<&str> = a.children.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(kids, ["ingest:run-b", "ingest:run-c"], "oldest first");
    assert_eq!(a.at_ms, T0 + 5 * H, "the newest time in the thread");
    assert_eq!(a.state, "failed");
    assert_eq!(a.tone, "bad");
    assert!(!a.live);
    assert!(rows[1].live, "a running ingest is live work");
    assert!(
        a.facts
            .iter()
            .any(|(l, v)| l == "Files" && v == "1,200 of 1,500")
    );
    assert!(a.facts.iter().any(|(l, v)| l == "Bytes" && v == "3.1 GB"));
    assert_eq!(newest_run(a), "run-c");

    // The follow-up plans a finished run's detail offers, in the write's own shape.
    let detail = json!({ "actions": {
        "connection": "sample-b2", "size_bytes": 1000, "continue": true, "too_large": 3, "failed": 0,
    }});
    let plans = ingest_plan_actions("notes", "run-c", &detail);
    assert_eq!(plans.len(), 2);
    let write = action("data-ingest-plan").unwrap();
    for p in &plans {
        assert_eq!(p.target, json!("notes"));
        write.target(&p.target).unwrap();
        write.change(&p.change, Step::Begin).unwrap();
    }
    assert_eq!(plans[1].change["only"], "too_large");
    assert!(
        ingest_plan_actions("notes", "run-c", &json!({})).is_empty(),
        "no connection, no plan"
    );
}

#[test]
fn timeline_folds_ci_jobs_into_their_landing_and_executors_into_their_planner() {
    // Before slice A's fields: no created_at, no `landing` on CI; the task names it.
    let landings = json!([
        { "id": "land-1", "branch": "claude/sample", "commit": "abcdef0123456", "state": "testing",
          "workers": ["core"], "incident": false, "detail": "Run the sample\nmore",
          "updated_at": T0 + 2 * H },
        { "id": "land-2", "branch": "claude/other", "commit": "0123456abcdef", "state": "landed",
          "detail": "", "updated_at": T0 + 9 * H, "created_at": T0 + 7 * H,
          "finished_at": T0 + 9 * H, "by": "Sam Sample", "test_job": "ci-3" },
    ]);
    let ci = json!({ "jobs": [
        { "id": "ci-1", "job": "test", "task": "land land-1 claude/sample", "state": "running",
          "created_at": T0 + H, "started_at": T0 + H, "finished_at": null, "commit": "abcdef0" },
        { "id": "ci-3", "job": "test", "task": "something else", "landing": "land-2",
          "state": "succeeded", "created_at": T0 + 7 * H, "started_at": T0 + 7 * H,
          "finished_at": T0 + 8 * H, "duration_ms": H },
        { "id": "ci-9", "job": "test", "task": "nightly", "state": "succeeded", "created_at": T0 },
    ]});
    assert_eq!(ci_landing(&ci["jobs"][0]).as_deref(), Some("land-1"));
    assert_eq!(ci_landing(&ci["jobs"][2]), None);
    let rows = landing_rows("home", &landings, &ci);
    assert_eq!(rows.len(), 2);
    let (l1, l2) = (&rows[0], &rows[1]);
    assert_eq!(
        l1.started_ms,
        T0 + H,
        "no created_at: the first CI job's start"
    );
    assert_eq!(l1.children[0].id, "ci_job:ci-1");
    assert!(l1.live);
    assert_eq!(l1.tone, "run");
    assert_eq!(l1.subtitle.as_deref(), Some("Run the sample"));
    assert_eq!(l2.started_ms, T0 + 7 * H);
    assert_eq!(l2.ended_ms, Some(T0 + 9 * H));
    assert_eq!(l2.by.as_deref(), Some("Sam Sample"));
    assert_eq!(l2.children.len(), 1);
    assert!(
        l2.facts
            .iter()
            .any(|(l, v)| l == "Tests" && v == "succeeded")
    );
    assert_eq!(
        l2.children[0].facts,
        [("Took".to_string(), "1 h".to_string())]
    );

    let status = json!({ "runs": [
        { "run": "p-1", "role": "planner", "state": "running", "parent_run": null,
          "name": "Plan the sample", "created_at": T0, "started_at": T0, "ended_at": null,
          "spent": { "turns": 7, "cost_usd": 0.4, "total_cost": "$1.25" } },
        { "run": "e-1", "role": "executor", "state": "done", "parent_run": "p-1",
          "brief": "Do part one", "created_at": T0 + H, "started_at": T0 + H,
          "ended_at": T0 + 2 * H, "spent": { "cost_usd": 0.5 } },
        { "run": "e-2", "role": "executor", "state": "running", "parent_run": "e-1",
          "brief": "Nested", "created_at": T0 + 3 * H, "ended_at": null, "spent": {} },
        { "run": "s-1", "role": "solo", "state": "failed", "parent_run": "elsewhere",
          "brief": "Alone", "created_at": T0, "ended_at": T0 + H, "spent": {} },
    ]});
    let runs = agent_rows("home", &status);
    assert_eq!(runs.len(), 2);
    let p = runs.iter().find(|r| r.id == "agent_run:p-1").unwrap();
    let kids: Vec<&str> = p.children.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(kids, ["agent_run:e-1", "agent_run:e-2"]);
    assert_eq!(p.usd, Some(1.25), "a planner's total");
    assert_eq!(p.at_ms, T0 + 3 * H);
    assert!(p.live);
}

#[test]
fn timeline_attaches_the_approval_that_started_a_run() {
    let mut rows = ingest_rows(
        "notes",
        &json!({ "jobs": [
            job("run-a", "copy", None, "done", T0, Some(T0 + H)),
            job("run-b", "continuation", Some("run-a"), "done", T0 + 2 * H, Some(T0 + 3 * H)),
        ]}),
    );
    let decided = vec![
        json!({ "id": "apr-1", "kind": "tool_call", "subject": "data_ingest_start",
                "instance": "notes", "state": "used", "tool": "data_ingest_start",
                "status": "done", "summary": "Start it", "error": null,
                "decided_ms": T0 + 2 * H, "run": "run-b" }),
        json!({ "id": "apr-2", "kind": "tool_call", "subject": "secrets_request",
                "instance": null, "state": "denied", "tool": "secrets_request", "status": null,
                "summary": null, "error": null, "decided_ms": T0, "run": null }),
    ];
    attach(&mut rows, decided_rows(&decided, "home"), &BTreeMap::new());
    assert_eq!(rows.len(), 2);
    let by = rows[0]
        .approved_by
        .as_ref()
        .expect("attached to the thread");
    assert_eq!(by.id, "approval:apr-1");
    assert_eq!(by.tone, "ok");
    assert_eq!(rows[1].id, "approval:apr-2");
    assert_eq!(rows[1].instance, "home", "no instance: the home space");
    assert_eq!(rows[1].title, "Denied request");
    assert_eq!(rows[1].tone, "stop");

    // Until `decided_for` is there: `recent`, each used.
    let recent = decided_from_recent(&json!({ "recent": [
        { "id": "apr-3", "kind": "tool_call", "subject": "x", "instance": "docs",
          "tool": "site_deploy", "status": "done", "decided_ms": T0 },
    ]}));
    assert_eq!(recent[0]["state"], "used");
    assert_eq!(recent[0]["decided_ms"], T0);

    let pending = pending_rows(
        &json!({ "calls": [
            { "id": "apr-9", "tool": "site_deploy", "args": { "instance": "docs" },
              "plain": "Deploy docs", "created_ms": T0, "caller": "Robin Example" },
        ], "drafts": [ { "id": "apr-8", "instance": "notes", "plain": "Save notes", "created_ms": T0 } ],
           "plans": [], "other": [] }),
        "home",
    );
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|r| r.live && r.tone == "warn"));
    assert_eq!(pending[0].instance, "docs");
    assert_eq!(pending[0].by.as_deref(), Some("Robin Example"));
}

#[test]
fn timeline_folds_approval_steps_without_hiding_a_pending_action() {
    use pigeon_capabilities::approvals;
    use pigeon_core::approval::{self, Kind, State};

    let mut root = approval::new(
        "first".into(),
        Kind::ToolCall,
        "data_ingest_plan".into(),
        "digest".into(),
        json!({}),
        json!({ "args": { "instance": "notes" } }),
        "caller".into(),
        None,
        T0,
    );
    root.state = State::Approved;
    root.decided_ms = Some(T0);
    approval::claim(&mut root, "data_ingest_plan", T0 + 1).unwrap();
    let answer = json!({"approval": "second"});
    assert!(approval::finish(
        &mut root,
        Ok(&answer),
        None,
        approvals::next_of(&answer),
        T0 + 2,
    ));
    // The queue outcome survives both timeline input paths.
    let first = approvals::decided_item(&root);
    assert_eq!(first["next"], "second");
    let recent = approvals::recent_item(&root, &[]).unwrap();
    assert_eq!(
        decided_from_recent(&json!({"recent": [recent]}))[0]["next"],
        "second"
    );

    let decided = vec![
        json!({"id": "third", "instance": "notes", "decided_ms": T0 + 2 * H,
               "summary": "Unique step text", "next": "waiting"}),
        json!({"id": "second", "instance": "notes", "decided_ms": T0 + H,
               "next": "third", "run": "run-b"}),
        first,
    ];
    let next = decided
        .iter()
        .map(|d| (d["id"].as_str().unwrap(), d["next"].as_str().unwrap()))
        .collect();
    let mut rows = pending_rows(
        &json!({"calls": [
            {"id": "waiting", "args": {"instance": "home"}, "created_ms": T0 + 3 * H}
        ]}),
        "home",
    );
    let prepared = decided_rows(&decided, "home");
    let mut standalone = rows.clone();
    attach(&mut standalone, prepared.clone(), &next);
    assert_eq!(standalone[1].id, "approval:first");
    assert_eq!(standalone[1].at_ms, T0 + 2 * H);
    assert!(standalone[1].matches("unique step text"));

    rows.extend(ingest_rows(
        "notes",
        &json!({"jobs": [
            job("run-a", "copy", None, "done", T0, Some(T0 + H)),
            job("run-b", "continuation", Some("run-a"), "done", T0 + H, Some(T0 + 2 * H)),
        ]}),
    ));
    attach(&mut rows, prepared, &next);
    for row in &mut rows {
        add_actions(row, &access(), Some("home"));
    }
    let (pinned, rest) = split_pinned(rows);
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].id, "approval:waiting");
    assert_eq!(pinned[0].actions.len(), 2);
    assert_eq!(pinned[0].actions[0].target, "waiting");
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].links["started_by"], "second");
    let thread = rest[0].approved_by.as_ref().unwrap();
    assert_eq!(thread.id, "approval:first");
    assert_eq!(thread.children[0].id, "approval:second");
    assert_eq!(thread.children[1].id, "approval:third");
    assert_eq!(thread.children[1].links["next"], "waiting");
    assert_eq!(thread.at_ms, T0 + 2 * H);
}

#[test]
fn timeline_keeps_approval_steps_with_missing_or_cyclic_hops() {
    let decided = ["b", "a", "isolated", "self"].map(|id| json!({"id": id}));
    let next = BTreeMap::from([
        ("a", "b"),
        ("b", "a"),
        ("isolated", "absent"),
        ("absent", "a"),
        ("self", "self"),
    ]);
    let mut rows = Vec::new();
    attach(&mut rows, decided_rows(&decided, "home"), &next);
    assert_eq!(
        rows.iter().map(|r| r.source.as_str()).collect::<Vec<_>>(),
        ["a", "isolated", "self"]
    );
    assert_eq!(rows[0].children.len(), 1);
    assert_eq!(rows[0].children[0].source, "b");
    assert!(!rows[1].links.contains_key("next"));
}

#[test]
fn timeline_maps_states_to_tones() {
    for (state, want) in [
        ("done", "ok"),
        ("landed", "ok"),
        ("live", "ok"),
        ("used", "ok"),
        ("succeeded", "ok"),
        ("failed", "bad"),
        ("test_failed", "bad"),
        ("gone", "bad"),
        ("over_budget", "bad"),
        ("pending", "warn"),
        ("awaiting_approval", "warn"),
        ("running", "run"),
        ("testing", "run"),
        ("cleaning_up", "run"),
        ("stopped", "stop"),
        ("cancelled", "stop"),
        ("denied", "stop"),
        ("superseded", "stop"),
        ("something new", "stop"),
    ] {
        assert_eq!(tone(state), want, "{state}");
    }
}

#[test]
fn timeline_projects_decided_approval_titles_and_outcomes() {
    // A stored plan can fail after the approval has been used. Exercise the same
    // claim/finish and projection that feed the live timeline.
    use pigeon_core::approval::{Record, claim, finish};
    let mut plan: Record = serde_json::from_value(json!({
        "id": "apr-private", "kind": "ingest_run", "subject": "run-private", "digest": "d",
        "summary": {"title": "Import the photo archive"}, "payload": {},
        "caller_id": "c", "state": "approved", "created_ms": T0, "expires_ms": T0 + H,
        "decided_ms": T0,
    }))
    .unwrap();
    claim(&mut plan, "data_ingest_start", T0).unwrap();
    plan.state = pigeon_core::approval::State::Used;
    assert!(finish(
        &mut plan,
        Err(
            "HTTP 403: <Code>AccessDenied</Code><Message>Bearer secret for apr-private</Message>\nrun-private"
        ),
        None,
        None,
        T0 + 1
    ));
    let d = pigeon_capabilities::approvals::decided_item(&plan);
    let (_, failed) = decided_rows(&[d], "home").pop().unwrap();
    assert_eq!(failed.title, "Import the photo archive");
    assert_eq!((&*failed.state, failed.tone), ("used", "bad"));
    assert_eq!(
        failed.subtitle.as_deref(),
        Some("Execution failed (HTTP 403: AccessDenied).")
    );
    assert_eq!(
        failed.facts,
        [
            ("Tool".into(), "data_ingest_start".into()),
            ("Outcome".into(), "failed".into())
        ]
    );
    assert_eq!(failed.links["approval"], "apr-private");

    use pigeon_capabilities::approvals::{decided_item, listing, recent_item};
    use pigeon_core::approval::State;

    let mut linked: Record = serde_json::from_value(json!({
        "id": "apr-linked", "kind": "linked_plan", "subject": "tenant-a", "digest": "d",
        "summary": {}, "payload": {}, "caller_id": "c", "state": "pending",
        "created_ms": T0 - 1, "expires_ms": T0 + H, "decided_ms": T0,
    }))
    .unwrap();
    assert_eq!(
        listing(std::slice::from_ref(&linked))["plans"][0]["plain"],
        "Apply the plan for tenant-a"
    );
    linked.state = State::Approved;
    claim(&mut linked, "instance_apply", T0).unwrap();
    let (_, running) = decided_rows(&[decided_item(&linked)], "home")
        .pop()
        .unwrap();
    assert_eq!(running.title, "Apply the plan for tenant-a");
    assert_eq!((&*running.state, running.tone), ("approved", "run"));
    assert_eq!(
        running.facts.last().unwrap(),
        &("Outcome".into(), "running".into())
    );
    let recent = decided_from_recent(&json!({ "recent": [recent_item(&linked, &[])] }));
    assert_eq!(recent[0]["state"], "approved");

    linked.state = State::Used;
    let error = worker::Error::RustError(format!(
        "/accounts/account-private/workers/scripts/script-private: 403: {}\nHTTP 500: private",
        json!([
            {"code": 10000, "message": "resource-private: code 45678"},
            {"code": "98765", "message": "not a numeric code"},
            {"code": 10001, "message": "denied"},
        ])
    ));
    assert!(finish(
        &mut linked,
        Err(&error.to_string()),
        None,
        None,
        T0 + 1
    ));
    let (_, failed) = decided_rows(&[decided_item(&linked)], "home")
        .pop()
        .unwrap();
    let wire = serde_json::to_value(&failed).unwrap();
    check_row(&wire);
    assert_eq!(wire["title"], "Apply the plan for tenant-a");
    assert_eq!(wire["state"], "used");
    assert_eq!(wire["tone"], "bad");
    assert_eq!(
        wire["subtitle"],
        "Execution failed (HTTP 403: 10000, 10001)."
    );

    let rows = decided_rows(
        &[
            json!({"id": "apr-legacy", "kind": "ingest_run", "subject": "run-private",
               "state": "denied", "title": "Plan run-private", "summary": "Went to run-private"}),
            json!({"id": "apr-long", "title": "site deployment", "state": "used", "status": "done",
               "summary": format!("\n{}deploy tomorrow\nprivate details", "café ".repeat(31))}),
            json!({"id": "apr-unknown", "state": "approved", "status": "failed",
               "error": "token=[secret]\nHTTP 403: AccessDenied"}),
        ],
        "home",
    );
    assert_eq!(rows[0].1.title, "Denied request");
    assert!(rows[0].1.subtitle.is_none());
    assert_eq!((&*rows[1].1.state, rows[1].1.tone), ("used", "ok"));
    assert_eq!((&*rows[2].1.state, rows[2].1.tone), ("approved", "bad"));
    assert_eq!(
        rows[1].1.subtitle.as_deref(),
        Some(format!("{}…", "café ".repeat(31).trim_end()).as_str())
    );
    assert_eq!(
        rows[2].1.subtitle.as_deref(),
        Some("Execution failed. See the approval for details.")
    );
}

#[test]
fn timeline_keeps_useful_landing_detail_without_provider_bodies_or_split_words() {
    let why = format!(
        "Cannot replay the commit: {}",
        "conflict in café.rs; ".repeat(5)
    );
    // land_list compacts first: check the subtitle after the same producer and adapter as live.
    let landings = [
        json!({"id": "rebase", "state": "rebase_refused", "detail": format!("{why}{}\nmore", "x".repeat(200))}),
        json!({"id": "word", "state": "rebase_refused", "detail": "é".repeat(161)}),
        json!({"id": "provider", "state": "deploy_failed", "detail": format!(
            "retrying: /zones/{}/dns_records/private: 403: [{{\"code\":81057,\"message\":\"private\"}}]", "secret".repeat(30))}),
    ].map(|row| pigeon_capabilities::land::digest::compact(&row, false));
    let rows = landing_rows(
        "home",
        &json!({"landings": landings}),
        &json!({"jobs": [
            {"id": "ci-1", "landing": "provider", "job": "deploy", "state": "failed",
              "detail": "/accounts/private/workers/scripts/private: 502: the answer is not JSON: private"},
        ]}),
    );
    assert_eq!(rows[0].tone, "bad");
    assert_eq!(
        rows[0].subtitle.as_deref(),
        Some(format!("{}…", why.trim_end()).as_str())
    );
    assert_eq!(rows[1].subtitle.as_deref(), Some("…"));
    assert_eq!(
        rows[2].subtitle.as_deref(),
        Some("Provider request failed (HTTP 403: 81057).")
    );
    assert_eq!(
        rows[2].children[0].facts,
        [(
            "Detail".into(),
            "Provider request failed (HTTP 502).".into()
        )]
    );
}

fn sample_rows() -> Vec<Row> {
    let mut rows = ingest_rows(
        "notes",
        &json!({ "jobs": [ job("run-a", "copy", None, "done", T0, Some(T0 + H)) ]}),
    );
    rows.extend(release_rows(
        "docs",
        &json!({ "site": "docs", "releases": [
            { "release": "rel-new", "live": true, "commit": "abc1234",
              "base_url": "https://docs.example.org/", "published_at": T0 + 10 * H,
              "published_by": "Sam Sample" },
            { "release": "release-ooooooooooooooooooooooooooooooooooooooooooo", "live": false, "commit": "def5678", "published_at": T0 + 5 * H },
            { "release": "rel-unknown", "live": false },
        ]}),
    ));
    rows.extend(landing_rows(
        "home",
        &json!([{ "id": "land-1", "branch": "claude/sample", "state": "landed",
                  "created_at": T0 + 2 * H, "updated_at": T0 + 3 * H,
                  "finished_at": T0 + 3 * H }]),
        &json!({ "jobs": [] }),
    ));
    rows
}

#[test]
fn timeline_filters_by_range_groups_and_text_and_pages_with_a_cursor() {
    let rows = sample_rows();
    assert_eq!(rows.len(), 4, "a release without published_at is left out");
    let rel = rows.iter().find(|r| r.id == "release:rel-new").unwrap();
    assert_eq!(rel.subtitle.as_deref(), Some("docs.example.org"));
    assert_eq!(rel.by.as_deref(), Some("Sam Sample"));

    let q = |v: Value| Query::parse(&v).unwrap();
    let all = q(json!({ "from_ms": T0, "to_ms": T0 + 20 * H }));
    assert_eq!(all.limit, 50);
    let (got, cursor) = page(rows.clone(), &all);
    let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "release:rel-new",
            "release:release-ooooooooooooooooooooooooooooooooooooooooooo",
            "landing:land-1",
            "ingest:run-a"
        ],
        "newest first"
    );
    assert!(cursor.is_none());

    // Range: overlap, not containment.
    let (got, _) = page(
        rows.clone(),
        &q(json!({ "from_ms": T0 + H / 2, "to_ms": T0 + 2 * H })),
    );
    let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["landing:land-1", "ingest:run-a"]);

    let (got, _) = page(
        rows.clone(),
        &q(json!({ "from_ms": T0, "to_ms": T0 + 20 * H, "groups": ["sites"] })),
    );
    assert!(got.iter().all(|r| r.group == "sites") && got.len() == 2);
    let (got, _) = page(
        rows.clone(),
        &q(json!({ "from_ms": T0, "to_ms": T0 + 20 * H, "q": "  DEF5678 " })),
    );
    assert_eq!(got.len(), 1, "case-insensitive, over the facts");
    assert_eq!(
        got[0].id,
        "release:release-ooooooooooooooooooooooooooooooooooooooooooo"
    );

    // Paging: two at a time, the cursor carrying on exactly where the page ended.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..3 {
        let mut a = json!({ "from_ms": T0, "to_ms": T0 + 20 * H, "limit": 2 });
        if let Some(c) = &cursor {
            a["cursor"] = json!(c);
        }
        let (got, next) = page(rows.clone(), &q(a));
        seen.extend(got.into_iter().map(|r| r.id));
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        seen,
        [
            "release:rel-new",
            "release:release-ooooooooooooooooooooooooooooooooooooooooooo",
            "landing:land-1",
            "ingest:run-a"
        ]
    );
    let c = encode_cursor(T0 + 3 * H, "landing:land-1");
    assert_eq!(
        decode_cursor(&c),
        Some((T0 + 3 * H, "landing:land-1".to_string()))
    );
    assert_eq!(decode_cursor("not a cursor!"), None);

    for bad in [
        json!({ "to_ms": 1 }),
        json!({ "from_ms": 2, "to_ms": 1 }),
        json!({ "from_ms": 1, "to_ms": 2, "groups": ["nope"] }),
        json!({ "from_ms": 1, "to_ms": 2, "limit": 0 }),
        json!({ "from_ms": 1, "to_ms": 2, "limit": 101 }),
        json!({ "from_ms": 1, "to_ms": 2, "cursor": "%%" }),
    ] {
        assert!(Query::parse(&bad).is_err(), "{bad}");
    }
}

#[test]
fn timeline_covers_only_the_persons_spaces_and_offers_only_what_they_may_do() {
    let a = access();
    assert_eq!(spaces(&a, None).unwrap(), ["docs", "home", "notes"]);
    assert_eq!(spaces(&a, Some("docs")).unwrap(), ["docs"]);
    assert!(spaces(&a, Some("secret")).is_err(), "not a member");
    assert!(spaces(&a, Some("nowhere")).is_err());
    let admin = Access {
        admin: true,
        ..access()
    };
    assert_eq!(spaces(&admin, None).unwrap().len(), 4);

    let mut rows = sample_rows();
    rows.extend(landing_rows(
        "home",
        &json!([{ "id": "land-2", "branch": "claude/x", "state": "awaiting_approval",
                  "updated_at": T0 }]),
        &json!({}),
    ));
    rows.extend(pending_rows(
        &json!({ "calls": [
            { "id": "apr-d", "tool": "site_deploy", "args": { "instance": "docs" }, "created_ms": T0 },
            { "id": "apr-n", "tool": "site_deploy", "args": { "instance": "notes" }, "created_ms": T0 },
        ]}),
        "home",
    ));
    for r in &mut rows {
        add_actions(r, &a, Some("home"));
    }
    let acts = |id: &str| -> Vec<&str> {
        rows.iter()
            .find(|r| r.id == id)
            .unwrap()
            .actions
            .iter()
            .map(|x| x.action)
            .collect()
    };
    assert!(
        acts("release:release-ooooooooooooooooooooooooooooooooooooooooooo").is_empty(),
        "a viewer of docs may not roll it back"
    );
    assert!(
        acts("approval:apr-d").is_empty(),
        "nor decide its approvals"
    );
    assert_eq!(
        acts("approval:apr-n"),
        ["approval-approve", "approval-deny"]
    );
    assert_eq!(acts("landing:land-2"), ["land-cancel"]);
    assert!(
        acts("landing:land-1").is_empty(),
        "landed: nothing to cancel"
    );
    let cancel = &rows
        .iter()
        .find(|r| r.id == "landing:land-2")
        .unwrap()
        .actions[0];
    let write = action("land-cancel").unwrap();
    write.target(&cancel.target).unwrap();
    write.change(&cancel.change, Step::Begin).unwrap();

    let docs_operator = Access {
        roles: BTreeMap::from([("docs".into(), Role::Operator)]),
        ..access()
    };
    let mut rel = release_rows(
        "docs",
        &json!({ "releases": [{ "release": "release-ooooooooooooooooooooooooooooooooooooooooooo", "live": false, "published_at": T0 }] }),
    );
    add_actions(&mut rel[0], &docs_operator, Some("home"));
    let rollback = &rel[0].actions[0];
    assert_eq!(rollback.action, "site-rollback");
    let write = action("site-rollback").unwrap();
    write.target(&rollback.target).unwrap();
    write.change(&rollback.change, Step::Begin).unwrap();

    let (pinned, rest) = split_pinned(rows);
    assert!(pinned.iter().any(|r| r.id == "landing:land-2"));
    assert!(pinned.iter().any(|r| r.id == "approval:apr-n"));
    assert!(rest.iter().all(|r| !r.live));
}

#[test]
fn timeline_summary_groups_activity_and_cost() {
    assert_eq!(day_of(0), "1970-01-01");
    assert_eq!(day_of(day_ms("2026-12-01").unwrap() + H), "2026-12-01");
    assert_eq!(
        day_ms("2024-02-29").map(day_of).as_deref(),
        Some("2024-02-29")
    );
    let now = day_ms("2026-12-01").unwrap() + 12 * H;
    let (from, to) = range_bounds("7d", now).unwrap();
    assert_eq!(to - from, 7 * 24 * H);
    assert_eq!(days_between(from, to).len(), 8);
    assert_eq!(range_bounds("all", now), Some((0, now)));
    assert!(range_bounds("2d", now).is_none());
    assert_eq!(cost_range("31d"), ("31d", "all"));

    let rows = sample_rows();
    let groups = summary_groups(&rows, 0, now);
    assert_eq!(groups["sites"]["count"], 2);
    assert_eq!(groups["sites"]["events"].as_array().unwrap().len(), 2);
    assert_eq!(groups["data"]["spans"][0]["id"], "ingest:run-a");
    assert_eq!(groups["platform"]["spans"][0]["end_ms"], T0 + 3 * H);
    assert_eq!(groups["appr"]["count"], 0);

    let d0 = day_of(T0);
    let days = vec![d0.clone()];
    // With cost_daily's groups: each taken as it is, trimmed to the range.
    let with_groups = json!({
        "anthropic": { "total": 1.0 }, "unavailable": [], "stored_from": "2026-11-01",
        "groups": {
            "sites": { "total": 0.2, "by_day": { d0.clone(): 0.2 } },
            "data": { "total": 9.0, "by_day": { d0.clone(): 9.0 } },
            "platform": { "total": 5.5, "by_day": { d0.clone(): 1.5, "1999-01-01": 4.0 } },
        },
    });
    let full = CostScope {
        platform: true,
        data_from_cost: true,
    };
    let c = cost_summary(Some(&with_groups), &days, &rows, full);
    assert_eq!(c["by_group"]["platform"]["total"], 1.5);
    assert_eq!(c["by_group"]["data"]["total"], 9.0);
    assert_eq!(c["by_group"]["sites"]["total"], 0.2);
    assert_eq!(c["total"], 10.7);
    assert_eq!(c["model_cost"], "included");
    assert_eq!(c["stored_from"], "2026-11-01");
    assert_eq!(c["per_space"], false);
    // One space's data: the runs' own estimates.
    let one = CostScope {
        platform: true,
        data_from_cost: false,
    };
    let c = cost_summary(Some(&with_groups), &days, &rows, one);
    assert_eq!(c["by_group"]["data"]["total"], 0.5);

    // Without groups: Platform from the Cloudflare lines, model cost out when Anthropic is.
    let old = json!({
        "anthropic": null,
        "unavailable": [{ "source": "Anthropic", "why": "no key" }],
        "cloudflare": { "lines": [
            { "name": "CI Containers", "by_day": { d0.clone(): 0.25 } },
            { "name": "Workers", "by_day": { d0.clone(): 0.5 } },
        ]},
        "ai_gateway": { "by_model": [ { "name": "Opus", "by_day": { d0.clone(): 3.0 } } ] },
    });
    let c = cost_summary(Some(&old), &days, &rows, full);
    assert_eq!(c["by_group"]["platform"]["total"], 0.75);
    assert_eq!(c["by_group"]["data"]["total"], 0.5);
    assert_eq!(c["model_cost"], "excluded");

    // A person who may not see the home space: only their runs' cost.
    let none = CostScope {
        platform: false,
        data_from_cost: false,
    };
    let c = cost_summary(Some(&old), &days, &rows, none);
    assert_eq!(c["by_group"]["platform"]["total"], 0.0);
    assert_eq!(c["total"], 0.5);
    assert_eq!(c["per_space"], true);
}

#[test]
fn timeline_summary_counts_nested_records_in_their_group_and_range() {
    let mut rows = ingest_rows(
        "notes",
        &json!({ "jobs": [
        job("old", "copy", None, "failed", T0 - H, Some(T0 - 1)),
        job("new", "continuation", Some("old"), "done", T0, Some(T0 + H)),
    ] }),
    );
    let decided = decided_rows(
        &[json!({
            "id": "apr-failed", "instance": "notes", "run": "new", "state": "used",
            "decided_ms": T0, "tool": "data_ingest_start", "status": "failed",
            "error": "Source listing refused: HTTP 403: AccessDenied, private provider payload"
        })],
        "home",
    );
    let duplicate = decided[0].1.clone();
    attach(&mut rows, decided, &BTreeMap::new());
    let tally = |key, count| json!({ "key": key, "count": count });
    let groups = summary_groups(&rows, T0, T0 + H);
    assert_eq!(groups["data"]["count"], 1, "the chart still counts threads");
    assert_eq!(
        groups["data"]["breakdown"]["by_outcome"],
        json!([tally("done", 1)])
    );
    assert_eq!(groups["data"]["breakdown"]["failure_reasons"], json!([]));
    assert_eq!(
        groups["appr"]["count"], 0,
        "attached approvals are not chart events"
    );
    assert_eq!(
        groups["appr"]["breakdown"],
        json!({
            "by_outcome": [tally("failed", 1)], "by_space": [tally("notes", 1)],
            "by_tool": [tally("data_ingest_start", 1)], "failure_reasons": [tally("permission_denied", 1)],
        })
    );
    assert!(!groups.to_string().contains("private provider payload"));
    rows.push(duplicate);
    let repeated = summary_groups(&rows, T0, T0 + H);
    assert_eq!(repeated["appr"]["breakdown"], groups["appr"]["breakdown"]);
}

#[test]
fn timeline_summary_uses_states_and_safe_approval_reasons() {
    let mut ok = job("ok", "copy", None, "done", T0, Some(T0 + H));
    ok["outcome"] = json!("failed"); // Display detail is not a state, even if it looks like one.
    let mut failed = job("bad", "copy", None, "failed", T0, Some(T0 + H));
    failed["outcome"] = json!("private ingest detail");
    let mut rows = ingest_rows("notes", &json!({ "jobs": [ok, failed] }));
    let decided: Vec<_> = [
        ("success", "done", "HTTP 403: AccessDenied"),
        ("unknown_status", "private status", "HTTP 403: AccessDenied"),
        (
            "permission",
            "failed",
            "HTTP 403: AccessDenied private folder",
        ),
        (
            "interrupted",
            "failed",
            "interrupted while running: private step",
        ),
        (
            "provider",
            "failed",
            "/accounts/private: 502: [{\"code\":123,\"message\":\"private\"}]",
        ),
        ("limited", "failed", "HTTP 429: SlowDown"),
        ("missing", "failed", "HTTP 404: NoSuchBucket"),
        ("timeout", "failed", "HTTP 504"),
        ("unknown", "failed", "private message"),
    ]
    .into_iter()
    .map(|(id, status, error)| {
        json!({
            "id": id, "instance": "notes", "state": "used", "status": status,
            "decided_ms": T0, "error": error,
        })
    })
    .collect();
    attach(&mut rows, decided_rows(&decided, "home"), &BTreeMap::new());
    let groups = summary_groups(&rows, T0, T0 + H);
    let tally = |key, count| json!({ "key": key, "count": count });
    assert_eq!(
        groups["data"]["breakdown"]["by_outcome"],
        json!([tally("done", 1), tally("failed", 1)])
    );
    assert_eq!(
        groups["data"]["breakdown"]["failure_reasons"],
        json!([tally("failed", 1)])
    );
    assert_eq!(
        groups["appr"]["breakdown"]["by_outcome"],
        json!([tally("failed", 7), tally("done", 1), tally("used", 1)])
    );
    assert_eq!(
        groups["appr"]["breakdown"]["failure_reasons"],
        json!([
            tally("failed", 1),
            tally("interrupted", 1),
            tally("permission_denied", 1),
            tally("provider_error", 1),
            tally("rate_limited", 1),
            tally("resource_not_found", 1),
            tally("timed_out", 1),
        ])
    );
    assert!(!groups.to_string().contains("private"));
    for r in rows.iter().filter(|r| r.kind == "approval") {
        assert!(r.facts.iter().all(|(key, _)| key != "Error"));
        assert!(!r.subtitle.as_deref().unwrap_or("").contains("private"));
    }
}

#[test]
fn timeline_summary_limits_and_ranks_breakdowns_and_marks_source_gaps() {
    let mut rows = Vec::new();
    for n in (0..10).rev() {
        let space = format!("space-{n}");
        rows.extend(ingest_rows(
            &space,
            &json!({ "jobs": [
            job("shared", "copy", None, "done", T0, Some(T0 + H)),
        ] }),
        ));
    }
    rows.extend(ingest_rows(
        "space-9",
        &json!({ "jobs": [
        job("other", "copy", None, "done", T0, Some(T0 + H)),
    ] }),
    ));
    let groups = summary_groups(&rows, T0, T0 + H);
    let spaces = groups["data"]["breakdown"]["by_space"].as_array().unwrap();
    assert_eq!(spaces.len(), 8);
    assert_eq!(spaces[0], json!({ "key": "space-9", "count": 2 }));
    for n in 0..7 {
        assert_eq!(
            spaces[n + 1],
            json!({ "key": format!("space-{n}"), "count": 1 })
        );
    }
    rows.reverse();
    assert_eq!(
        summary_groups(&rows, T0, T0 + H)["data"]["breakdown"],
        groups["data"]["breakdown"]
    );

    let gap = |source| json!({ "source": source, "why": "sample" });
    use timeline::summary_incomplete;
    assert!(summary_incomplete(&[], true).is_empty());
    assert_eq!(
        summary_incomplete(&[gap("jobs_list (notes)"), gap("jobs_list (home)")], true),
        ["data"]
    );
    assert_eq!(
        summary_incomplete(
            &[gap("approvals (decided)"), gap("app_cards"), gap("ci_jobs")],
            false
        ),
        ["platform", "appr"]
    );
    assert_eq!(
        summary_incomplete(&[gap("spaces"), gap("instance_record (notes)")], false),
        ["sites", "data"]
    );
    assert_eq!(
        summary_incomplete(&[gap("site_releases (notes)")], false),
        ["sites"]
    );
    for source in ["approvals_list", "approvals (decided)", "app_cards"] {
        assert_eq!(summary_incomplete(&[gap(source)], true), ["appr"]);
    }
    for source in [
        "ci_jobs",
        "land_list",
        "ai_agents_status",
        "AI Gateway",
        "agent roles",
        "Anthropic",
        "model cost",
    ] {
        assert_eq!(summary_incomplete(&[gap(source)], true), ["platform"]);
    }
    assert_eq!(
        summary_incomplete(&[gap("billable usage")], true),
        ["sites", "platform"]
    );
    assert_eq!(
        summary_incomplete(&[gap("cost_daily")], true),
        timeline::COST_GROUPS
    );
    assert_eq!(
        summary_incomplete(&[gap("cost_daily")], false),
        ["sites", "platform"]
    );
    assert_eq!(
        summary_incomplete(&[gap("stored rollups")], true),
        timeline::COST_GROUPS
    );
}

/// The contract's keys of a Row.
const ROW_KEYS: [&str; 18] = [
    "id",
    "group",
    "kind",
    "instance",
    "title",
    "subtitle",
    "state",
    "tone",
    "started_ms",
    "ended_ms",
    "at_ms",
    "usd",
    "by",
    "facts",
    "children",
    "approved_by",
    "actions",
    "links",
];

fn check_row(r: &Value) {
    for k in ROW_KEYS {
        assert!(r.get(k).is_some(), "{}: {k}", r["id"]);
    }
    let kind = r["kind"].as_str().unwrap();
    assert!(timeline::GROUPS.contains(&r["group"].as_str().unwrap()));
    assert!(r["id"].as_str().unwrap().starts_with(&format!("{kind}:")));
    let facts = r["facts"].as_array().unwrap();
    for f in facts {
        assert_eq!(f.as_array().unwrap().len(), 2);
    }
    let state = r["state"].as_str().unwrap();
    let status = if kind == "approval" {
        facts
            .iter()
            .find(|f| f[0] == "Outcome")
            .and_then(|f| f[1].as_str())
    } else {
        None
    };
    assert_eq!(r["tone"], tone(status.unwrap_or(state)), "{}", r["id"]);
    for a in r["actions"].as_array().unwrap() {
        let w = action(a["action"].as_str().unwrap()).expect("a real write");
        w.target(&a["target"]).unwrap();
        w.change(&a["change"], Step::Begin).unwrap();
        assert!(a["label"].is_string());
    }
    for c in r["children"].as_array().unwrap() {
        check_row(c);
    }
    if !r["approved_by"].is_null() {
        check_row(&r["approved_by"]);
    }
}

/// The recorded answers are in the contract's shape, with tones from their outcomes or states and actions
/// each a real write with a target and change that write accepts; the adapters' rows have
/// exactly the contract's keys.
#[test]
fn timeline_fixtures_follow_the_contract() {
    let fixture = |name: &str| -> Value {
        let path = format!(
            "{}/src/console/web/fixtures/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    };
    let list = fixture(LIST);
    for r in list["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .chain(list["rows"].as_array().unwrap())
    {
        check_row(r);
    }

    let row = serde_json::to_value(&sample_rows()[0]).unwrap();
    let mut keys: Vec<&str> = row
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut want = ROW_KEYS.to_vec();
    want.sort_unstable();
    assert_eq!(keys, want);

    let summary = fixture(SUMMARY);
    for k in [
        "range",
        "from_ms",
        "to_ms",
        "days",
        "groups",
        "incomplete",
        "cost",
        "unavailable",
    ] {
        assert!(summary.get(k).is_some(), "timeline_summary: {k}");
    }
    assert_eq!(
        summary["incomplete"],
        json!(timeline::summary_incomplete(
            summary["unavailable"].as_array().unwrap(),
            true,
        ))
    );
    let approvals = &summary["groups"]["appr"];
    let events = approvals["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["id"] == "approval:apr-91aa" && e["tone"] == "bad")
    );
    assert!(
        !events.iter().any(|e| e["id"] == "approval:apr-7d2f"),
        "the success is attached"
    );
    assert!(
        approvals["breakdown"]["failure_reasons"]
            .as_array()
            .unwrap()
            .contains(&json!({ "key": "permission_denied", "count": 1 }))
    );
    for group in timeline::GROUPS {
        for dim in ["by_outcome", "by_space", "by_tool", "failure_reasons"] {
            let entries = summary["groups"][group]["breakdown"][dim]
                .as_array()
                .unwrap();
            assert!(entries.len() <= 8);
            for e in entries {
                assert!(e["key"].is_string());
                assert!(e["count"].as_u64().unwrap() > 0);
            }
        }
    }
    for k in [
        "total",
        "stored_from",
        "by_group",
        "model_cost",
        "per_space",
    ] {
        assert!(summary["cost"].get(k).is_some(), "cost: {k}");
    }
    for g in timeline::COST_GROUPS {
        assert!(summary["cost"]["by_group"][g]["by_day"].is_object(), "{g}");
    }
}

/// The timeline narrows `jobs_list` and `land_list` to its range with `since` wherever the person
/// may pass it (an operator; anyone where the console's read takes it), never with a null, and
/// reads them whole otherwise. `jobs_list` keeps the jobs that may reach `since`: started at
/// most two days before it.
#[test]
fn timeline_passes_its_range_to_the_producers() {
    use pigeon_capabilities::jobs::{LIST as JOBS, LONGEST_MS, TOOLS, reaches, since_arg};
    use timeline::narrowed;

    let from = 1_700_000_000_000_i64;
    let jobs = narrowed(JOBS, json!({}), Some(from), true);
    assert_eq!(jobs, json!({ "since": from }));
    let land = narrowed("land_list", json!({ "limit": 50 }), Some(from), true);
    assert_eq!(land, json!({ "limit": 50, "since": from }));
    // A viewer passes it only where the console's read takes it, so the read is never refused.
    for tool in [JOBS, "land_list"] {
        let viewer = narrowed(tool, json!({ "limit": 50 }), Some(from), false);
        let with = json!({ "limit": 50, "since": from });
        if allowed(tool, &with) {
            assert_eq!(viewer, with, "{tool}");
        } else {
            assert_eq!(viewer, json!({ "limit": 50 }), "{tool}");
        }
    }
    // No range start (All time), or a tool that takes none: unchanged, never `"since": null`.
    for since in [None, Some(0)] {
        assert_eq!(
            narrowed("land_list", json!({ "limit": 50 }), since, true),
            json!({ "limit": 50 })
        );
    }
    assert_eq!(
        narrowed("site_releases", json!({ "limit": 50 }), Some(from), true),
        json!({ "limit": 50 })
    );
    // `jobs_list` takes `since` on the instance endpoint, beside its filters.
    let reg = TOOLS.iter().find(|r| r.name == JOBS).unwrap();
    assert!(reg.arguments.contains(&"since"));
    assert_eq!(since_arg(&json!({})), Ok(None));
    assert_eq!(since_arg(&json!({ "since": null })), Ok(None));
    assert_eq!(since_arg(&json!({ "since": from })), Ok(Some(from)));
    assert!(since_arg(&json!({ "since": "yesterday" })).is_err());
    assert!(since_arg(&json!({ "since": -1 })).is_err());
    assert!(reaches(0, None));
    assert!(reaches(from, Some(from)));
    assert!(reaches(from - LONGEST_MS, Some(from)));
    assert!(!reaches(from - LONGEST_MS - 1, Some(from)));
    assert_eq!(LONGEST_MS, 2 * 86_400_000);
}

/// A delegation to grant (`approval_grant`, docs/plans/approval-delegation.md) waits for the
/// person's passkey on Needs you like any approval. `approvals_list` lists it under `grants`, never
/// `other`, and the timeline pins only what `pending_rows` turns into rows: it must turn grants
/// into rows too, or the console's Needs you says "nothing waits for your passkey" while the
/// grant waits (the bug of 2 December). Pinned on its instance, asked by its grantee, with Deny
/// and Approve with passkey; `app_inbox` keeps it for that instance, so the card draws its lines.
#[test]
fn timeline_pins_a_delegation_grant_waiting_for_the_passkey() {
    use pigeon_capabilities::approvals;
    use pigeon_capabilities::console::ops::inbox_for;
    use pigeon_core::approval::{self, Kind};
    use pigeon_core::approval_grant as ag;

    let kind = Kind::Other(ag::KIND.into());
    let payload = json!({ "tool": "data_ingest_plan", "instance": "notes" });
    let digest = approval::payload_digest(&kind, "notes", &payload);
    let grant = approval::new(
        "grant-1".into(),
        kind,
        "notes".into(),
        digest,
        json!({ "grantee": "Cloudflare MCP Portal", "instance": "notes", "tool": "data_ingest_plan",
                "uses": 2, "until_ms": T0 + 8 * H, "lines": ["Only on notes"] }),
        payload,
        "svc-portal".into(),
        Some("u-sample".into()),
        T0,
    );
    let listing = approvals::listing(std::slice::from_ref(&grant));
    assert_eq!(listing["other"], json!([]));
    assert_eq!(listing["grants"][0]["id"], "grant-1");

    // All spaces and the grant's own space both pin it; another space does not.
    for (scope, want) in [(None, 1), (Some("notes"), 1), (Some("docs"), 0)] {
        let listed = match scope {
            Some(s) => inbox_for(listing.clone(), s, false),
            None => listing.clone(),
        };
        assert_eq!(
            listed["grants"].as_array().unwrap().len(),
            want,
            "{scope:?}"
        );
        let mut rows = pending_rows(&listed, "home");
        for row in &mut rows {
            add_actions(row, &access(), Some("home"));
        }
        let (pinned, rest) = split_pinned(rows);
        assert!(rest.is_empty());
        assert_eq!(pinned.len(), want, "{scope:?}");
        if want == 0 {
            continue;
        }
        let row = &pinned[0];
        assert_eq!(row.kind, "approval");
        assert_eq!(row.state, "pending");
        assert_eq!(row.instance, "notes");
        assert_eq!(row.links["approval"], "grant-1");
        assert_eq!(row.by.as_deref(), Some("Cloudflare MCP Portal"));
        assert_eq!(row.subtitle.as_deref(), Some("Delegation"));
        assert_eq!(
            row.title,
            "Let Cloudflare MCP Portal approve data_ingest_plan on notes"
        );
        let acts: Vec<(&str, &Value)> = row.actions.iter().map(|a| (a.action, &a.target)).collect();
        assert_eq!(
            acts,
            [
                ("approval-approve", &json!("grant-1")),
                ("approval-deny", &json!("grant-1"))
            ]
        );
    }
}

/// A draft for a space that does not exist yet (its record starts from version 0) waits on the
/// home space: no space's view could hold it, so the person never saw it (the bug of
/// 3 December). A draft for an existing space stays on its own space.
#[test]
fn timeline_pins_a_new_space_draft_on_home() {
    use pigeon_capabilities::console::ops::inbox_for;

    let listing = json!({
        "drafts": [
            { "id": "d-new", "instance": "fresh", "plain": "Save the changes to instance fresh",
              "created_ms": T0, "summary": { "instance": "fresh", "version_from": 0, "changes": [] } },
            { "id": "d-old", "instance": "notes", "plain": "Save the changes to instance notes",
              "created_ms": T0, "summary": { "instance": "notes", "version_from": 4, "changes": [] } },
        ],
    });
    assert!(timeline::new_space(&listing["drafts"][0]));
    assert!(!timeline::new_space(&listing["drafts"][1]));

    // The home view keeps the new space's draft; another space's view does not.
    let ids = |v: &Value| -> Vec<String> {
        v["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids(&inbox_for(listing.clone(), "home", true)), ["d-new"]);
    assert_eq!(ids(&inbox_for(listing.clone(), "notes", false)), ["d-old"]);
    assert!(ids(&inbox_for(listing.clone(), "docs", false)).is_empty());

    let mut rows = pending_rows(&listing, "home");
    for row in &mut rows {
        add_actions(row, &access(), Some("home"));
    }
    let new = rows
        .iter()
        .find(|r| r.source == json!("d-new"))
        .expect("new space row");
    assert_eq!(new.instance, "home");
    assert_eq!(new.subtitle.as_deref(), Some("New space fresh"));
    assert!(new.actions.iter().any(|a| a.action == "approval-approve"));
    let old = rows
        .iter()
        .find(|r| r.source == json!("d-old"))
        .expect("existing space row");
    assert_eq!(old.instance, "notes");
    assert_eq!(old.subtitle.as_deref(), Some("Instance draft"));
}
