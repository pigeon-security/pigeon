use pigeon_capabilities::jobs_audit::diagnostic_object;
use serde_json::{Value, json};

fn terminal() -> Value {
    json!({
        "id": "0123456789abcdef0123456789abcdef",
        "state": "gone",
        "health": "passed",
        "started_ms": 100,
        "deadline_ms": 500,
        "finished_ms": 501,
        "compute_estimate": {
            "estimated_usd_micros": 4, "usd_micros_per_hour": 35710,
            "duration_ms": 401, "deletion_confirmed": true, "ignored": "private details"
        },
        "events": [
            {"at_ms": 110, "stage": "image_build", "outcome": "succeeded", "output": "private log"},
            {"at_ms": 501, "stage": "cleanup", "outcome": "confirmed"}
        ],
        "error": "provider details",
        "credential": "private credential data"
    })
}

#[test]
fn jobs_audit_contains_only_bounded_structured_diagnostics() {
    let mut job = terminal();
    let first = diagnostic_object("owner/demo", &job).unwrap();
    let document: Value = serde_json::from_slice(&first.json).unwrap();
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "instance_id": "owner/demo",
            "job_type": "digitalocean-runner-check",
            "run_id": "0123456789abcdef0123456789abcdef",
            "provider": "digitalocean",
            "job": {
                "id": "0123456789abcdef0123456789abcdef",
                "state": "gone",
                "health": "passed",
                "started_ms": 100,
                "deadline_ms": 500,
                "finished_ms": 501,
                "compute_estimate": {
                    "estimated_usd_micros": 4, "usd_micros_per_hour": 35710,
                    "duration_ms": 401, "deletion_confirmed": true
                },
                "events": [
                    {"at_ms": 110, "stage": "image_build", "outcome": "succeeded"},
                    {"at_ms": 501, "stage": "cleanup", "outcome": "confirmed"}
                ]
            }
        })
    );
    assert!(
        first
            .key
            .starts_with("audit/v1/instances/owner%2Fdemo/jobs/digitalocean-runner-check/0123456789abcdef0123456789abcdef/terminal/")
    );
    job["error"] = json!("changed human error");
    assert_eq!(
        diagnostic_object("owner/demo", &job).unwrap().key,
        first.key
    );
    job["health"] = json!("failed");
    assert_ne!(
        diagnostic_object("owner/demo", &job).unwrap().key,
        first.key
    );
}

#[test]
fn jobs_audit_rejects_unbounded_unstructured_or_nonterminal_records() {
    let mut job = terminal();
    assert!(diagnostic_object("../demo", &job).is_none());
    job["state"] = json!("waiting");
    assert!(diagnostic_object("demo", &job).is_none());
    job["state"] = json!("gone");
    job["events"][0]["stage"] = json!("untrusted input");
    assert!(diagnostic_object("demo", &job).is_none());
    job["events"] = json!(vec![job["events"][1].clone(); 33]);
    assert!(diagnostic_object("demo", &job).is_none());
}

#[test]
fn jobs_audit_destination_requires_a_linked_jobs_bucket() {
    use pigeon_capabilities::instances::record::{Instance, Rules, validate};

    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    let problems = |account: Value, capabilities: Value| {
        let record: Instance = serde_json::from_value(json!({
            "id": "demo", "title": "Demo", "account": account, "capabilities": capabilities
        }))
        .unwrap();
        validate(&record, &[], &rules)
            .into_iter()
            .any(|problem| problem.contains("The audit bucket"))
    };
    let linked = json!({"kind":"linked","account_id":"00000000000000000000000000000000"});
    let jobs = json!({"jobs":{"audit_bucket":"private-audit"}});
    assert!(!problems(linked.clone(), jobs.clone()));
    assert!(problems(json!({"kind":"home"}), jobs.clone()));
    assert!(problems(json!({"kind":"linked"}), jobs));
    assert!(problems(
        linked.clone(),
        json!({"digitalocean":{"audit_bucket":"private-audit"}})
    ));
    assert!(problems(
        linked,
        json!({"jobs":{"audit_bucket":"../public"}})
    ));
}

#[test]
fn jobs_audit_default_names_do_not_mix_namespaced_and_flat_instances() {
    use pigeon_capabilities::jobs_audit::default_bucket;

    assert_eq!(default_bucket("willowgraysen"), "willowgraysen-jobs-audit");
    assert_ne!(default_bucket("owner/demo"), default_bucket("owner-demo"));
    let long = default_bucket(&"a".repeat(64));
    assert!(long.len() <= 63);
    assert!(long.ends_with("-jobs-audit"));
    for name in [long, default_bucket("owner/demo")] {
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }
}

#[test]
fn jobs_audit_profile_requires_console_setup_before_draft_apply() {
    use pigeon_capabilities::instances::record::{Instance, approval_problems, jobs_audit_change};

    let prior: Instance =
        serde_json::from_value(json!({"id":"demo","title":"Demo","account":{"kind":"linked"}}))
            .unwrap();
    let mut next = prior.clone();
    next.capabilities.insert("jobs".into(), Default::default());
    assert!(jobs_audit_change(Some(&prior), &next));
    assert!(
        approval_problems(&next, std::slice::from_ref(&prior))
            .iter()
            .any(|problem| problem.contains("required Jobs audit bucket"))
    );

    let legacy = next.clone();
    next.capabilities.get_mut("jobs").unwrap().audit_bucket = Some("demo-jobs-audit".into());
    assert!(jobs_audit_change(Some(&legacy), &next));
    assert!(!approval_problems(&next, std::slice::from_ref(&legacy)).is_empty());

    let mut no_setup = legacy.clone();
    no_setup.title = "Renamed title".into();
    assert!(!jobs_audit_change(Some(&legacy), &no_setup));
    assert!(approval_problems(&no_setup, &[legacy]).is_empty());

    let mut disabled = next.clone();
    disabled.capabilities.clear();
    assert!(!jobs_audit_change(Some(&next), &disabled));
}

#[test]
fn pipeline_terminal_audit_is_stable_and_scoped() {
    use pigeon_ingest::audit::{
        Cleanup, PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal, terminal_object,
    };

    let mut terminal = PipelineTerminal {
        run_id: "run-123".into(),
        started_ms: 100,
        finished_ms: 200,
        outcome: PipelineOutcome::Succeeded,
        cleanup: Some(Cleanup::Confirmed),
        counts: PipelineCounts {
            stored: 2,
            ..PipelineCounts::default()
        },
        estimated_usd_micros: Some(5),
    };
    let object = terminal_object("owner/demo", PipelineKind::ScalewayIngest, &terminal).unwrap();
    assert!(
        object
            .key
            .starts_with("audit/v1/instances/owner%2Fdemo/jobs/scaleway-ingest/run-123/terminal/")
    );
    assert_eq!(
        object.key,
        terminal_object("owner/demo", PipelineKind::ScalewayIngest, &terminal)
            .unwrap()
            .key
    );
    let body: Value = serde_json::from_slice(&object.json).unwrap();
    assert_eq!(body["job"]["cleanup"], "confirmed");
    assert_eq!(body["job"]["counts"]["stored"], 2);
    assert!(terminal_object("../demo", PipelineKind::ScalewayIngest, &terminal).is_none());
    assert!(terminal_object("pigeon.dev", PipelineKind::EmailIngest, &terminal).is_some());
    assert!(terminal_object("pigeon..dev", PipelineKind::EmailIngest, &terminal).is_none());
    terminal.run_id = "run/123".into();
    assert!(terminal_object("owner/demo", PipelineKind::ScalewayIngest, &terminal).is_none());
}

// ---- Jobs: one read of every producer (docs/plans/jobs-unified.md) ----

fn run_record(
    run: &str,
    host: &str,
    dry_run: bool,
    started_ms: i64,
) -> pigeon_capabilities::ingest::RunRecord {
    serde_json::from_value(json!({
        "run": run, "instance": "demo", "host": host, "source": "backblaze:demo",
        "bucket": "wg-snapshot", "region": "ca-east-006", "vm": null, "vm_deleted": false,
        "destination": { "endpoint": "https://a.r2.cloudflarestorage.com", "bucket": "demo-data" },
        "approval": "a1", "commit": "ba85d34e20aa0000000000000000000000000000",
        "dry_run": dry_run, "started_ms": started_ms,
    }))
    .unwrap()
}

fn counters(files: u64, listed: u64) -> pigeon_ingest::manifest::Counters {
    serde_json::from_value(json!({
        "listed": listed, "listed_bytes": listed * 10, "files": files, "members": 0,
        "bytes_read": files * 10, "uploaded": files / 2, "uploaded_bytes": files * 5,
        "would_upload": 0, "would_upload_bytes": 0, "duplicates": files / 2,
        "duplicate_bytes": files * 5, "conflicts": 0, "failed": 3, "skipped": 0,
        "archives_opened": 0, "archives_not_opened": 0,
    }))
    .unwrap()
}

fn status(
    run: &str,
    state: &str,
    files: u64,
    listed: u64,
    eta: Option<u64>,
) -> pigeon_ingest::manifest::Status {
    serde_json::from_value(json!({
        "run": run, "state": state, "dry_run": false, "counters": counters(files, listed),
        "started_ms": 1_000, "updated_ms": 2_000, "read_rate": 1.0, "eta_s": eta, "last_error": null,
    }))
    .unwrap()
}

#[test]
fn jobs_adapters_map_each_producer_group_shards_and_filter() {
    use pigeon_capabilities::jobs::{
        Ended, Filter, IngestFacts, Kind, State, assemble, capped, dedupe, from_health,
        from_ingest, group, ingest_detail,
    };
    let hour = 3_600_000;
    let now = 100 * hour;

    // A runner check: its health decides the state once the Droplet is gone.
    let check = json!({
        "id": "0123456789abcdef0123456789abcdef", "state": "gone", "health": "passed",
        "started_ms": 10, "deadline_ms": 20, "finished_ms": 15, "estimated_usd": 0.004,
        "provider_state": "absent", "audit_status": "stored", "events": [],
    });
    let job = from_health(&check).unwrap();
    assert_eq!(
        (
            job.kind,
            job.state,
            job.provider.as_str(),
            job.machine.as_str(),
            job.subject.as_str()
        ),
        (
            Kind::RunnerCheck,
            State::Done,
            "digitalocean",
            "droplet",
            "runner check"
        )
    );
    assert_eq!(
        job.audit_status,
        Some(pigeon_capabilities::jobs_audit::ExportStatus::Stored)
    );
    let mut other = check.clone();
    other["state"] = json!("waiting");
    assert_eq!(from_health(&other).unwrap().state, State::Running);
    other["state"] = json!("gone");
    other["health"] = json!("failed");
    assert_eq!(from_health(&other).unwrap().state, State::Failed);

    // A Cloudflare copy, running: progress from its status, a percentage once listed in full.
    let rec = run_record("r-copy", "cloudflare", false, now - hour);
    let mut f = IngestFacts {
        managed: true,
        deadline_ms: Some(now + hour),
        status: Some(status("r-copy", "running", 44, 100, Some(60))),
        job: Some(json!({ "source": { "prefix": "txt/" } })),
        ..Default::default()
    };
    let row = from_ingest(&rec, &f, now);
    assert_eq!((row.kind, row.state), (Kind::Copy, State::Running));
    assert_eq!(row.subject, "wg-snapshot/txt/");
    assert_eq!(
        (row.provider.as_str(), row.machine.as_str()),
        ("cloudflare", "container")
    );
    let p = row.progress.clone().unwrap();
    assert_eq!(
        (p.files_done, p.files_listed, p.percent),
        (44, 100, Some(44))
    );
    let usd = row.estimated_usd.unwrap();
    assert!(usd > 0.39 && usd < 0.41, "{usd}");
    f.status = Some(status("r-copy", "running", 44, 100, None));
    assert_eq!(
        from_ingest(&rec, &f, now).progress.unwrap().percent,
        None,
        "listing still running"
    );

    // Its ended forms: a stop a person asked for, and the runner stopping at its cap.
    let ended = |outcome: &str, finished: i64, requested: bool| {
        let f = IngestFacts {
            managed: true,
            deadline_ms: Some(now),
            stop_requested: requested,
            terminal: Some(Ended {
                outcome: outcome.into(),
                finished_ms: Some(finished),
                counters: Some(counters(50, 100)),
            }),
            ..Default::default()
        };
        from_ingest(
            &run_record("r", "cloudflare", false, now - 10 * hour),
            &f,
            now + hour,
        )
    };
    assert_eq!(
        ended("cancelled", now - 4 * 60_000, false).label,
        "Stopped (cap)"
    );
    assert_eq!(ended("cancelled", now - 4 * 60_000, true).label, "Stopped");
    assert_eq!(ended("cancelled", now - 5 * hour, false).label, "Stopped");
    assert_eq!(
        ended("stopped_at_cap", now - 5 * hour, true).label,
        "Stopped (cap)"
    );
    assert_eq!(ended("succeeded", now, false).state, State::Done);
    assert_eq!(ended("failed", now, false).state, State::Failed);
    assert!(capped(0, 600_000, 590_000, false));
    assert!(!capped(0, 600_000, 590_000, true));
    assert!(!capped(0, 10 * hour, hour, false));

    // Kinds from job.json: continuation, large-file pick-up, dry run.
    let kind = |job: Value, dry: bool| {
        let f = IngestFacts {
            job: Some(job),
            ..Default::default()
        };
        from_ingest(&run_record("k", "cloudflare", dry, 0), &f, now).kind
    };
    assert_eq!(
        kind(json!({ "resume": { "run": "prior" } }), false),
        Kind::Continuation
    );
    assert_eq!(
        kind(
            json!({ "resume": { "run": "prior" }, "only_over": 16 }),
            false
        ),
        Kind::TooLargePickup
    );
    assert_eq!(kind(json!({}), true), Kind::DryRun);

    // A DigitalOcean run the index and its producer both list appears once, the fuller one.
    let do_rec = run_record("r-do", "digitalocean", false, now - 2 * hour);
    let running = || IngestFacts {
        stage: Some("running".into()),
        managed: true,
        ..Default::default()
    };
    let runs = dedupe(vec![
        (do_rec.clone(), IngestFacts::default()),
        (rec.clone(), IngestFacts::default()),
        (do_rec.clone(), running()),
    ]);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].1.stage.as_deref(), Some("running"));
    let do_row = from_ingest(&runs[0].0, &runs[0].1, now);
    assert_eq!(
        (do_row.machine.as_str(), do_row.state),
        ("droplet", State::Running)
    );
    let queued = IngestFacts {
        stage: Some("queue_droplet".into()),
        ..Default::default()
    };
    assert_eq!(from_ingest(&do_rec, &queued, now).state, State::Queued);

    // A sharded run: its shards fold into it, summed.
    let parent = IngestFacts {
        managed: true,
        deadline_ms: Some(now + hour),
        shards: vec!["p-s0".into(), "p-s1".into()],
        ..Default::default()
    };
    let shard = |i: u32, files: u64| IngestFacts {
        managed: true,
        deadline_ms: Some(now + hour),
        parent: Some("p".into()),
        status: Some(status(&format!("p-s{i}"), "running", files, 100, Some(1))),
        ..Default::default()
    };
    let started = now - hour;
    let rows = vec![
        from_ingest(&run_record("p", "cloudflare", false, started), &parent, now),
        from_ingest(
            &run_record("p-s0", "cloudflare", false, started),
            &shard(0, 30),
            now,
        ),
        from_ingest(
            &run_record("p-s1", "cloudflare", false, started),
            &shard(1, 50),
            now,
        ),
    ];
    let grouped = group(rows);
    assert_eq!(grouped.len(), 1);
    let p = grouped[0].progress.clone().unwrap();
    assert_eq!(
        (p.files_done, p.files_listed, p.percent),
        (80, 200, Some(40))
    );
    assert_eq!(grouped[0].state, State::Running);
    assert_eq!(grouped[0].shards, ["p-s0", "p-s1"]);

    // Filters: Copy takes continuations, providers and states narrow, unknown words refuse.
    let continued = IngestFacts {
        job: Some(json!({ "resume": { "run": "x" } })),
        ..Default::default()
    };
    let all_runs = vec![
        (rec.clone(), continued),
        (
            run_record("dry", "cloudflare", true, now - 3 * hour),
            IngestFacts::default(),
        ),
        (do_rec.clone(), running()),
    ];
    let list = |args: Value| {
        let filter = Filter::from_args(&args).unwrap();
        assemble(std::slice::from_ref(&check), &all_runs, &filter, now)
            .into_iter()
            .map(|j| j.id)
            .collect::<Vec<_>>()
    };
    let check_id = "0123456789abcdef0123456789abcdef";
    assert_eq!(list(json!({})), ["r-copy", "r-do", "dry", check_id]);
    assert_eq!(list(json!({ "kind": "copy" })), ["r-copy", "r-do"]);
    assert_eq!(list(json!({ "kind": "dry_run" })), ["dry"]);
    assert_eq!(list(json!({ "kind": "check" })), [check_id]);
    assert_eq!(
        list(json!({ "provider": "digitalocean" })),
        ["r-do", check_id]
    );
    assert_eq!(list(json!({ "state": "ended", "kind": "all" })), [check_id]);
    assert!(Filter::from_args(&json!({ "kind": "everything" })).is_err());
    assert!(Filter::from_args(&json!({ "provider": "aws" })).is_err());
    assert!(Filter::from_args(&json!({ "state": 3 })).is_err());

    // A finished Backblaze run's detail offers only the plans that apply.
    let f = IngestFacts {
        managed: true,
        connection: Some("b2".into()),
        deadline_ms: Some(now),
        status: Some(status("r", "stopped", 50, 100, Some(1))),
        terminal: Some(Ended {
            outcome: "cancelled".into(),
            finished_ms: Some(now - 60_000),
            counters: Some(counters(50, 100)),
        }),
        ..Default::default()
    };
    let r = run_record("r", "cloudflare", false, now - 10 * hour);
    let row = from_ingest(&r, &f, now);
    let report = json!({
        "counters": counters(50, 100), "flags": [["too_large", 262]], "budget_spent": false,
    });
    let d = ingest_detail(&row, &r, &f, Some(&report), None, false);
    assert_eq!(d["actions"]["continue"], true);
    assert_eq!(d["actions"]["too_large"], 262);
    assert_eq!(
        d["actions"]["failed"], 0,
        "no failed-file pick-up until the plan takes one"
    );
    assert_eq!(d["actions"]["size_bytes"], 1000);
    assert_eq!(d["run"]["failed"], 3);
    let d = ingest_detail(&row, &r, &f, Some(&report), None, true);
    assert_eq!(d["actions"]["failed"], 3);
    let unmanaged = IngestFacts {
        connection: None,
        ..f.clone()
    };
    let d = ingest_detail(&row, &r, &unmanaged, Some(&report), None, true);
    assert_eq!(d["actions"]["continue"], false);
}

#[test]
fn jobs_view_and_reads_follow_any_producer_for_viewers() {
    use pigeon_capabilities::console::ops::{allowed, read_keys};
    use pigeon_capabilities::instances::record::Instance;
    use pigeon_capabilities::instances::tools::{Scope, bind_global};
    use pigeon_capabilities::membership::{Role, tool_need};

    let record = |capabilities: Value| -> Instance {
        serde_json::from_value(json!({
            "id": "demo", "title": "Demo", "account": { "kind": "home" },
            "capabilities": capabilities,
        }))
        .unwrap()
    };
    let views = |r: &Instance| {
        Scope::new(r)
            .unwrap()
            .views()
            .iter()
            .map(|v| format!("{}:{}/{}", v.capability, v.view.area, v.view.id))
            .collect::<Vec<_>>()
    };
    // Data Ingest alone: it brings Jobs › Runs and the two reads.
    let ingest = record(json!({ "data": { "tier": "lite" }, "data-ingest": {} }));
    let v = views(&ingest);
    assert!(v.contains(&"data-ingest:jobs/runs".to_string()), "{v:?}");
    let args = json!({ "instance": "demo", "kind": "copy" });
    assert!(bind_global("demo", Some(&ingest), "jobs_list", &args).is_ok());
    assert!(bind_global("demo", Some(&ingest), "jobs_get", &json!({ "id": "r" })).is_ok());
    assert!(
        bind_global(
            "demo",
            Some(&ingest),
            "digitalocean_droplet_jobs",
            &json!({})
        )
        .is_err()
    );
    assert!(bind_global("demo", Some(&ingest), "jobs_list", &json!({ "run": "r" })).is_err());
    // The jobs capability owns them when enabled, beside the runner-check history.
    let both = record(json!({ "jobs": {}, "data": { "tier": "lite" }, "data-ingest": {} }));
    let v = views(&both);
    assert!(v.contains(&"jobs:jobs/runs".to_string()), "{v:?}");
    assert!(!v.contains(&"data-ingest:jobs/runs".to_string()));
    assert!(bind_global("demo", Some(&both), "jobs_list", &json!({})).is_ok());
    assert!(bind_global("demo", Some(&both), "digitalocean_droplet_jobs", &json!({})).is_ok());
    // No producer: no Jobs.
    let none = record(json!({}));
    assert!(views(&none).iter().all(|v| !v.contains("jobs/")));
    assert!(bind_global("demo", Some(&none), "jobs_list", &json!({})).is_err());

    // Viewers read them from the console; anything else the tool takes needs an operator.
    assert_eq!(
        read_keys("jobs_list"),
        Some(&["instance", "kind", "provider", "state"][..])
    );
    assert!(allowed(
        "jobs_get",
        &json!({ "instance": "demo", "id": "r" })
    ));
    assert!(!allowed(
        "jobs_get",
        &json!({ "instance": "demo", "id": "r", "run": "x" })
    ));
    assert_eq!(
        tool_need("data-ingest", "jobs_list", &args),
        Some(Role::Viewer)
    );
    assert_eq!(
        tool_need(
            "data-ingest",
            "jobs_list",
            &json!({ "instance": "demo", "limit": 5 })
        ),
        Some(Role::Operator)
    );
}

#[test]
fn jobs_runner_self_stop_is_its_own_audit_outcome() {
    use pigeon_ingest::audit::{
        PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal, terminal_object,
    };
    let terminal = PipelineTerminal {
        run_id: "r1".into(),
        started_ms: 1,
        finished_ms: 2,
        outcome: PipelineOutcome::StoppedAtCap,
        cleanup: None,
        counts: PipelineCounts::default(),
        estimated_usd_micros: None,
    };
    let object = terminal_object("demo", PipelineKind::BackblazeIngest, &terminal).unwrap();
    let doc: Value = serde_json::from_slice(&object.json).unwrap();
    assert_eq!(doc["job"]["outcome"], "stopped_at_cap");
    // Older records keep reading.
    let old: PipelineOutcome = serde_json::from_value(json!("cancelled")).unwrap();
    assert!(matches!(old, PipelineOutcome::Cancelled));
}

#[test]
fn jobs_console_replaces_ingest_and_plans_only_through_the_write_path() {
    use pigeon_capabilities::console::page;
    use pigeon_capabilities::console::sections::area_named;
    use pigeon_capabilities::console::write::{Handler, Step, action};
    use pigeon_capabilities::membership::{Need, write_need};

    let asset = |name: &str| {
        page::ASSETS
            .iter()
            .find(|(path, ..)| path.ends_with(name))
            .unwrap()
            .2
    };
    // Ingest left the nav; an old Ingest link opens Jobs with Kind preset to Copy.
    assert!(area_named("ingest").is_none());
    let shell = asset("/shell.js");
    let redirect = shell
        .find("asked.area === \"ingest\"")
        .expect("the old route");
    let body = &shell[redirect..redirect + 300];
    assert!(body.contains("asked.area = \"jobs\""), "{body}");
    assert!(body.contains("kind: \"copy\""), "{body}");
    assert!(shell.contains("preset: preset?.area === area.id ? preset : null"));
    let data = asset("/views/data.js");
    assert!(data.contains("register(\"jobs\", \"runs\", jobs)"));
    assert!(!data.contains("register(\"ingest\""));
    assert!(data.contains("ctx.preset?.kind"));
    assert!(data.contains("ctx.op(\"jobs_list\""));

    // The plan buttons: a passkey write that calls data_ingest_plan for an operator, with only
    // a run, its connection, a pick-up and sizes.
    let plan = action("data-ingest-plan").unwrap();
    assert_eq!(plan.handler, Handler::Tool("data_ingest_plan"));
    assert!(matches!(
        write_need(plan, &json!("demo")),
        Need::On(Some(ref i), pigeon_capabilities::membership::Role::Operator) if i == "demo"
    ));
    let change = json!({
        "continue": "20261128-b2-wg-6f3494", "connection": "b2", "only": "too_large",
        "size_bytes": 1000, "max_live_bytes": 1000,
    });
    let checked = plan.change(&change, Step::Begin).unwrap();
    assert_eq!(checked, change);
    assert_eq!(
        plan.args(&json!("demo"), &checked),
        json!({
            "instance": "demo", "continue": "20261128-b2-wg-6f3494", "connection": "b2",
            "only": "too_large", "size_bytes": 1000, "max_live_bytes": 1000,
        })
    );
    for bad in [
        json!({ "continue": "../x", "connection": "b2" }),
        json!({ "continue": "r1", "connection": "b2", "only": "everything" }),
        json!({ "continue": "r1", "connection": "b2", "dry_run": false }),
        json!({ "continue": "r1", "connection": "b2", "size_bytes": -1 }),
        json!({ "continue": "r1" }),
    ] {
        assert!(plan.change(&bad, Step::Begin).is_err(), "{bad}");
    }
}
