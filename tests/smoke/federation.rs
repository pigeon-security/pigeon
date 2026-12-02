use pigeon_capabilities::digitalocean::health::{JOB, JOBS, STATUS};
use pigeon_capabilities::federation::{NAME, permitted};
use pigeon_capabilities::instances::record::{Instance, approval_problems};
use pigeon_capabilities::membership::Access;
use serde_json::json;

fn record(id: &str, home: bool, peer: &str, tools: &[&str]) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": if home { "home" } else { "linked" }},
        "version": 1,
        "capabilities": {
            NAME: {"federation": [{"peer": peer, "person": "person-a", "app": "chatgpt", "tools": tools}]}
        }
    })).unwrap()
}

fn access() -> Access {
    serde_json::from_value(json!({
        "person": "person-a",
        "home": "pigeon.dev",
        "instances": ["pigeon.dev", "home-a"],
        "roles": {"pigeon.dev": "owner", "home-a": "viewer"},
    }))
    .unwrap()
}

#[test]
fn platform_federation_requires_current_bilateral_trust_for_one_person_app_and_tool() {
    let mut home = record("pigeon.dev", true, "home-a", &[JOB, JOBS]);
    let mut linked = record("home-a", false, "pigeon.dev", &[JOBS, STATUS]);
    let access = access();
    let allowed = |home: &Instance, linked: &Instance, person, app, tool| {
        permitted(home, linked, &access, person, app, true, tool)
    };

    assert!(allowed(&home, &linked, "person-a", "chatgpt", JOBS));
    assert!(!allowed(&home, &linked, "person-a", "chatgpt", JOB));
    assert!(!allowed(&home, &linked, "person-a", "chatgpt", STATUS));
    assert!(!allowed(
        &home,
        &linked,
        "person-a",
        "chatgpt",
        "digitalocean_verify"
    ));
    assert!(!allowed(&home, &linked, "external", "chatgpt", JOBS));
    assert!(!allowed(&home, &linked, "person-a", "another-app", JOBS));
    assert!(!allowed(&linked, &home, "person-a", "chatgpt", JOBS));

    let remote_grant = linked.capabilities.remove(NAME).unwrap();
    assert!(!allowed(&home, &linked, "person-a", "chatgpt", JOBS));
    linked.capabilities.insert(NAME.into(), remote_grant);
    home.capabilities.remove(NAME);
    assert!(!allowed(&home, &linked, "person-a", "chatgpt", JOBS));
}

#[test]
fn platform_federation_uses_exact_membership_even_for_an_admin_and_blocks_draft_changes() {
    let home = record("pigeon.dev", true, "home-a", &[JOBS]);
    let linked = record("home-a", false, "pigeon.dev", &[JOBS]);
    let mut access = access();
    access.admin = true;
    access.roles.remove("home-a");
    assert!(!permitted(
        &home, &linked, &access, "person-a", "chatgpt", true, JOBS
    ));

    let mut disabled = linked.clone();
    disabled.capabilities.remove(NAME);
    assert!(
        approval_problems(&linked, std::slice::from_ref(&disabled))
            .iter()
            .any(|problem| problem.contains("MCP Federation"))
    );
    assert!(
        approval_problems(&disabled, &[linked])
            .iter()
            .any(|problem| problem.contains("MCP Federation"))
    );
}

#[test]
fn platform_federation_all_apps_expands_only_with_current_bilateral_oauth_trust() {
    let mut home = record("pigeon.dev", true, "home-a", &[JOBS]);
    let mut linked = record("home-a", false, "pigeon.dev", &[JOBS]);
    let widen = |record: &mut Instance| {
        let grant = &mut record.capabilities.get_mut(NAME).unwrap().federation[0];
        grant.app.clear();
        grant.all_apps = true;
    };
    let access = access();
    let can_read = |home: &Instance, linked: &Instance, app, registered| {
        permitted(home, linked, &access, "person-a", app, registered, JOBS)
    };

    widen(&mut home);
    assert!(can_read(&home, &linked, "chatgpt", true));
    assert!(!can_read(&home, &linked, "new-app", true));
    widen(&mut linked);
    assert!(can_read(&home, &linked, "new-app", true));
    assert!(!can_read(&home, &linked, "manual-service", false));
    assert!(!permitted(
        &home,
        &linked,
        &access,
        "other-person",
        "new-app",
        true,
        JOBS
    ));
    linked.capabilities.remove(NAME);
    assert!(!can_read(&home, &linked, "new-app", true));
}

/// A grant with no read tools, ticked none or sent with `tools` missing, is a field problem
/// ("Pick at least one tool." on `federation.<row>.tools`), never a parse error that refuses the
/// whole record; the other grants are still checked as a whole. Pure.
#[test]
fn federation_grant_with_no_tools_is_a_field_problem() {
    use pigeon_capabilities::console::options::problems;
    use pigeon_capabilities::federation::{NO_TOOLS, grant_problems};

    let with = |grants: serde_json::Value| -> Instance {
        serde_json::from_value(json!({
            "id": "home-a", "title": "w", "account": {"kind": "linked"}, "version": 1,
            "capabilities": { NAME: { "federation": grants } },
        }))
        .expect("a grant without tools still parses")
    };
    let good =
        json!({"peer": "pigeon.dev", "person": "person-a", "app": "chatgpt", "tools": [JOBS]});
    let missing = json!({"peer": "pigeon.dev", "person": "person-a", "app": "claude"});
    let empty = json!({"peer": "pigeon.dev", "person": "person-a", "all_apps": true, "tools": []});

    assert!(grant_problems(&with(json!([good.clone()]))).is_empty());
    for (row, bad) in [(1, missing), (1, empty)] {
        let record = with(json!([good.clone(), bad]));
        let found = problems(&record);
        let ours: Vec<_> = found.iter().filter(|p| p.capability == NAME).collect();
        assert_eq!(ours.len(), 1, "{found:?}");
        assert_eq!(ours[0].path, format!("federation.{row}.tools"));
        assert_eq!(ours[0].message, NO_TOOLS);
    }

    // A duplicate among the grants that do share tools is still the grants' problem.
    let twice =
        with(json!([good.clone(), good, {"peer": "pigeon.dev", "person": "x", "app": "y"}]));
    let paths: Vec<String> = grant_problems(&twice).into_iter().map(|p| p.path).collect();
    assert_eq!(paths, ["federation.2.tools", "federation"]);
}
