//! The console timeline's producers (docs/plans/console-timeline.md, slice A): the fields
//! `land_list`, `ci_jobs` and `site_releases` gained, decided approvals kept 31 days, and the
//! stored daily cost history with its groups and its once-a-day store. All made-up data.

use super::*;
use std::collections::BTreeMap;

/// `land_list` rows carry who started a landing, its test job and its times; `since` narrows
/// the query to rows updated at or after it.
#[test]
fn producers_land_list_rows_and_since() {
    use pigeon_capabilities::land::digest;
    use pigeon_capabilities::land::state::State;

    let row = json!({
        "id": "0a1b2c3d4e5f6a7b", "branch": "refs/heads/claude/example", "state": "landed",
        "by": "agent-one for Pat Example", "test_job": "job-1",
        "created_at": 100, "updated_at": 300, "finished_at": 300,
    });
    let c = digest::compact(&row, false);
    assert_eq!(c["by"], "agent-one for Pat Example");
    assert_eq!(c["test_job"], "job-1");
    assert_eq!(c["created_at"], 100);
    assert_eq!(c["updated_at"], 300);
    assert_eq!(c["finished_at"], 300);
    let live = digest::compact(&json!({ "id": "x", "created_at": 5 }), false);
    assert_eq!(live["finished_at"], Value::Null);

    assert_eq!(
        digest::list_sql(None, false),
        "SELECT * FROM landings ORDER BY created_at DESC LIMIT ?"
    );
    assert_eq!(
        digest::list_sql(None, true),
        "SELECT * FROM landings WHERE updated_at >= ? ORDER BY created_at DESC LIMIT ?"
    );
    assert_eq!(
        digest::list_sql(Some(&[State::Testing, State::Merged]), true),
        "SELECT * FROM landings WHERE state IN ('testing', 'merged') AND updated_at >= ? \
         ORDER BY created_at DESC LIMIT ?"
    );
}

/// A CI job names its landing from the Lander's task: `land <id> test` and
/// `land <id> deploy <worker>…`; any other task names none.
#[test]
fn producers_ci_job_landing() {
    use pigeon_ci::scheduler::landing_of;

    assert_eq!(
        landing_of("land 0a1b2c3d4e5f6a7b test").as_deref(),
        Some("0a1b2c3d4e5f6a7b")
    );
    assert_eq!(
        landing_of("land 0a1b2c3d4e5f6a7b deploy core").as_deref(),
        Some("0a1b2c3d4e5f6a7b")
    );
    assert_eq!(
        landing_of("land 0a1b2c3d4e5f6a7b deploy core (redeploy for incident 3)").as_deref(),
        Some("0a1b2c3d4e5f6a7b")
    );
    for other in [
        "",
        "land",
        "land 0a1b2c3d4e5f6a7b",
        "land 0a1b2c3d4e5f6a7b check",
        "smoke run",
        "landing 0a1b test",
    ] {
        assert_eq!(landing_of(other), None, "{other}");
    }
}

/// An in-memory site bucket.
#[derive(Default)]
struct Bucket(std::cell::RefCell<BTreeMap<String, Vec<u8>>>);

impl pigeon_core::site_publish::Store for Bucket {
    async fn list(&self, prefix: &str) -> worker::Result<Vec<String>> {
        Ok(self
            .0
            .borrow()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
    async fn get(&self, key: &str) -> worker::Result<Option<Vec<u8>>> {
        Ok(self.0.borrow().get(key).cloned())
    }
    async fn put(&self, key: &str, _ctype: &str, body: Vec<u8>) -> worker::Result<()> {
        self.0.borrow_mut().insert(key.to_string(), body);
        Ok(())
    }
    async fn put_objects(&self, objects: Vec<pigeon_core::r2::ObjectWrite>) -> worker::Result<()> {
        for o in objects {
            self.0.borrow_mut().insert(o.key, o.body);
        }
        Ok(())
    }
}

/// `activate` records when and by whom a release went live in a sidecar, never in its
/// provenance, so release ids do not change; `releases` answers it as `published_at` and
/// `published_by` (null without one), live first, then newest published.
#[test]
fn producers_site_release_sidecar_keeps_ids() {
    use super::core::token_block_on as run;
    use pigeon_core::site_publish::{self, Published};

    let files = || {
        vec![(
            "index.html".to_string(),
            b"<h1>Made-up page</h1>".to_vec(),
            "text/html; charset=utf-8".to_string(),
        )]
    };
    let provenance = |commit: char| {
        json!({
            "instance": "example-org/demo", "site": "demo",
            "base_url": "https://demo.example.test",
            "commit": commit.to_string().repeat(40), "template": "landing@1",
        })
    };
    let bucket = Bucket::default();
    let stage = |c: char| {
        run(site_publish::stage(
            &bucket,
            &provenance(c),
            files(),
            &mut |_| {},
        ))
        .unwrap()
        .release
    };
    let a = stage('a');
    // The id is the hash of the provenance and the manifest alone, as before: pinned.
    let manifest: pigeon_core::r2::Manifest =
        serde_json::from_slice(&bucket.0.borrow()[&pigeon_core::r2::manifest_key(&a)]).unwrap();
    assert_eq!(a, site_publish::release_id(&provenance('a'), &manifest));

    let by = site_publish::by_of(&json!({
        "user": { "id": "u1", "kind": "service", "name": "agent-one", "created_at": 0 },
        "acting_for": { "id": "u2", "kind": "standard", "name": "Pat Example", "created_at": 0 },
    }));
    assert_eq!(by.as_deref(), Some("agent-one for Pat Example"));
    assert_eq!(
        site_publish::by_of(&json!({ "user": { "name": "Pat Example" }, "acting_for": null }))
            .as_deref(),
        Some("Pat Example")
    );
    assert_eq!(site_publish::by_of(&Value::Null), None);

    let first = Published {
        at_ms: 1_000,
        by: by.as_deref(),
    };
    run(site_publish::activate(&bucket, &a, Some(&first))).unwrap();
    assert_eq!(site_publish::live_key(&a), format!("release-live/{a}.json"));
    assert!(bucket.0.borrow().contains_key(&site_publish::live_key(&a)));
    let meta: Value =
        serde_json::from_slice(&bucket.0.borrow()[&site_publish::release_key(&a)]).unwrap();
    assert_eq!(meta, provenance('a'), "the provenance is untouched");
    // Staging the same inputs again answers the same id after a publish.
    assert_eq!(stage('a'), a);

    let b = stage('b');
    let c = stage('c');
    let at = |ms| Published {
        at_ms: ms,
        by: Some("Pat Example"),
    };
    run(site_publish::activate(&bucket, &b, Some(&at(2_000)))).unwrap();
    // A rehearsal records nothing; a rollback records the time it went live again.
    run(site_publish::activate(&bucket, &c, None)).unwrap();
    assert!(!bucket.0.borrow().contains_key(&site_publish::live_key(&c)));
    run(site_publish::activate(&bucket, &a, Some(&at(3_000)))).unwrap();

    let out = run(site_publish::releases(
        &bucket,
        "example-org/demo",
        "demo",
        10,
    ))
    .unwrap();
    let rows = out["releases"].as_array().unwrap();
    let ids: Vec<&str> = rows
        .iter()
        .map(|r| r["release"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [a.as_str(), b.as_str(), c.as_str()]);
    assert_eq!(rows[0]["live"], true);
    assert_eq!(rows[0]["published_at"], 3_000);
    assert_eq!(rows[0]["published_by"], "Pat Example");
    assert_eq!(rows[1]["published_at"], 2_000);
    assert_eq!(rows[2]["published_at"], Value::Null);
    assert_eq!(rows[2]["published_by"], Value::Null);
    assert_eq!(
        site_publish::read_live(Some(b"not json")),
        (Value::Null, Value::Null)
    );
}

/// Decided approvals (approved, used, denied, expired) are kept 31 days after they expired, and
/// `decided` answers them newest first, in the contract's shape; pending ones are not decided.
#[test]
fn producers_decided_approvals_kept_31_days() {
    use pigeon_capabilities::approvals::{decided, decided_at};
    use pigeon_capabilities::users::{DECIDED_KEPT_MS, approvals_forget_before};
    use pigeon_core::approval::Record;

    const DAY: i64 = 86_400_000;
    assert_eq!(DECIDED_KEPT_MS, 31 * DAY);
    let now = 100 * DAY;
    assert_eq!(approvals_forget_before(now), now - 31 * DAY);

    let rec = |id: &str, state: &str, decided: Option<i64>, used: Option<i64>, exp: i64| {
        let mut r: Record = serde_json::from_value(json!({
            "id": id, "kind": "tool_call", "subject": "site_deploy", "digest": "d",
            "summary": { "args": { "instance": "example-org/demo" }, "run": "run1" },
            "caller_id": "c", "approver_id": null, "state": state,
            "created_ms": 0, "expires_ms": exp, "decided_by": null, "decided_ms": decided,
            "used_ms": used
        }))
        .unwrap();
        if id == "used" {
            r.outcome = Some(
                serde_json::from_value(json!({
                    "status": "done", "tool": "site_deploy", "started_ms": now - 2 * DAY,
                    "finished_ms": now - 2 * DAY, "summary": "Deployed.",
                }))
                .unwrap(),
            );
        }
        r
    };
    let records = [
        rec("pending", "pending", None, None, now + DAY),
        rec(
            "used",
            "used",
            Some(now - 2 * DAY),
            Some(now - 2 * DAY),
            now,
        ),
        rec(
            "denied",
            "denied",
            Some(now - 20 * DAY),
            None,
            now - 19 * DAY,
        ),
        rec("expired", "expired", None, None, now - 5 * DAY),
        rec("approved", "approved", Some(now - DAY), None, now),
        rec("old", "denied", Some(now - 40 * DAY), None, now - 39 * DAY),
    ];
    assert_eq!(decided_at(&records[3]), now - 5 * DAY, "expired undecided");
    let out = decided(&records, now - 31 * DAY);
    let ids: Vec<&str> = out.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["approved", "used", "expired", "denied"]);
    let used = &out[1];
    assert_eq!(
        used,
        &json!({
            "id": "used", "kind": "tool_call", "subject": "site_deploy",
            "instance": "example-org/demo", "state": "used", "tool": "site_deploy",
            "status": "done", "summary": "Deployed.", "error": null,
            "decided_ms": now - 2 * DAY, "run": "run1",
        })
    );
    assert_eq!(out[3]["state"], "denied");
    assert_eq!(out[3]["status"], Value::Null);
    // A shorter range keeps only what was decided in it.
    let day: Vec<Value> = decided(&records, now - DAY);
    assert_eq!(day.len(), 1);
}

/// Stored months are kept for good; `31d` covers 31 days; `groups` splits the cost into sites
/// (Workers, R2), platform (the other lines and model cost) and data (run estimates).
#[test]
fn producers_cost_history_and_groups() {
    use pigeon_capabilities::cost::*;

    let args = put_args("cost.daily.2026-03", "{}");
    assert_eq!(args["ttl_ms"], KEPT_MS);
    assert_eq!(
        KEPT_MS,
        100 * 365 * 24 * 3_600_000,
        "kept for good, as apple.rs keeps"
    );
    assert_eq!(group_of("Workers"), "sites");
    assert_eq!(group_of("R2"), "sites");
    for line in ["CI Containers", "Workers AI", "D1", "Other"] {
        assert_eq!(group_of(line), "platform", "{line}");
    }

    let today = "2026-03-31";
    let mut stored = BTreeMap::new();
    stored.insert(
        "2026-02".to_string(),
        json!({ "2026-02-28": { "cloudflare": { "Workers": 9.0 } } }),
    );
    stored.insert(
        "2026-03".to_string(),
        json!({
            "2026-03-01": {
                "cloudflare": { "Workers": 1.0, "R2": 0.5, "CI Containers": 2.0 },
                "models": { "Opus": 3.0 },
                "runs": { "example-org/demo": 0.25 },
            },
            "2026-03-15": { "runs": { "example-org/demo": 0.5, "example-org/other": 1.0 } },
        }),
    );
    let live = BTreeMap::new();
    let near = |v: &Value, x: f64| (v.as_f64().unwrap_or(f64::NAN) - x).abs() < 1e-9;
    let month = assemble("31d", today, &stored, &live, false, true, vec![], vec![]);
    assert_eq!(month["range"], "31d");
    let days = month["days"].as_array().unwrap();
    assert_eq!(days.len(), 31);
    assert_eq!(days[0], "2026-03-01");
    let g = &month["groups"];
    assert!(near(&g["sites"]["total"], 1.5));
    assert!(near(&g["platform"]["total"], 5.0));
    assert!(near(&g["platform"]["model"]["total"], 3.0));
    assert!(near(&g["data"]["total"], 1.75));
    assert!(near(&g["data"]["by_day"]["2026-03-15"], 1.5));
    assert!(near(&month["total"], 6.5));
    assert!(near(
        &json!(g["sites"]["total"].as_f64().unwrap() + g["platform"]["total"].as_f64().unwrap()),
        month["total"].as_f64().unwrap()
    ));
    assert_eq!(month["stored_from"], "2026-02-28");
    let all = assemble("all", today, &stored, &live, false, true, vec![], vec![]);
    assert!(near(&all["groups"]["sites"]["total"], 10.5));
    let week = assemble("7d", today, &stored, &live, false, true, vec![], vec![]);
    assert!(near(&week["groups"]["data"]["total"], 0.0));

    // Run estimates: by the UTC day each run started, only on the days asked.
    assert_eq!(day_of_ms(0), "1970-01-01");
    assert_eq!(day_of_ms(1_772_323_200_000), "2026-03-01");
    assert_eq!(day_of_ms(1_772_323_199_999), "2026-02-28");
    let jobs = json!({ "jobs": [
        { "started_ms": 1_772_323_200_000_i64, "estimated_usd": 0.5 },
        { "started_ms": 1_772_330_000_000_i64, "estimated_usd": 0.25 },
        { "started_ms": 1_772_323_199_999_i64, "estimated_usd": 9.0 },
        { "started_ms": 1_772_323_200_000_i64, "estimated_usd": null },
    ]});
    let wanted = vec!["2026-03-01".to_string()];
    let by = runs_by_day(&jobs, &wanted);
    assert_eq!(by.len(), 1);
    assert!((by["2026-03-01"] - 0.75).abs() < 1e-9);
    let mut spaces = BTreeMap::new();
    spaces.insert("example-org/demo".to_string(), by);
    let recs = runs_days(&spaces);
    assert_eq!(
        recs["2026-03-01"],
        json!({ "runs": { "example-org/demo": 0.75 } })
    );
    // A space not read this time keeps its stored figure.
    let merged = merge_day(
        &json!({ "runs": { "example-org/other": 1.0 }, "cloudflare": { "R2": 1.0 } }),
        &recs["2026-03-01"],
        false,
    );
    assert_eq!(
        merged,
        json!({
            "runs": { "example-org/demo": 0.75, "example-org/other": 1.0 },
            "cloudflare": { "R2": 1.0 },
        })
    );
}

/// The daily store runs once a UTC day: the first time over 31 days, then back to the day after
/// its last success (at least yesterday), never twice on one day.
#[test]
fn producers_cost_daily_gate() {
    use pigeon_capabilities::cost::{BACKFILL_DAYS, daily_due};

    let today = "2026-03-31";
    assert_eq!(BACKFILL_DAYS, 31);
    assert_eq!(daily_due(&Value::Null, today), Some(31));
    assert_eq!(
        daily_due(&json!({ "tried": today, "stored": "2026-03-30" }), today),
        None
    );
    assert_eq!(
        daily_due(&json!({ "tried": today, "stored": null }), today),
        None
    );
    assert_eq!(
        daily_due(
            &json!({ "tried": "2026-03-30", "stored": "2026-03-30" }),
            today
        ),
        Some(2)
    );
    assert_eq!(
        daily_due(
            &json!({ "tried": "2026-03-30", "stored": "2026-03-25" }),
            today
        ),
        Some(7)
    );
    assert_eq!(
        daily_due(
            &json!({ "tried": "2026-03-30", "stored": "2025-12-01" }),
            today
        ),
        Some(31)
    );
}
