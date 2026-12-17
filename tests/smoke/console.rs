//! The console's one write path (`console::write`), its one read path (`/app/op`'s allowlist),
//! the shell's contract with both and with `console_manifest` (P15), and the guard that the
//! first console is gone for good (`console_decommissioned`).

use super::*;

use pigeon_core::oauth::hash;

use pigeon_capabilities::console::ops::{INSTANCE_OPS, READS, allowed, inbox_for, read_keys};
use pigeon_capabilities::console::write::{
    ACTIONS, Handler, Policy, Step, Stored, action, digest, purpose, redeem, route,
};

/// The purpose `caller` gets for `id` with `target` and `change` at `step`, or why not.
fn bound_purpose(
    id: &str,
    caller: &str,
    target: Value,
    change: Value,
    step: Step,
) -> Result<String, String> {
    let a = action(id).unwrap();
    let target = a.target(&target)?;
    let change = a.change(&change, step)?;
    // Approval writes bind the current record too. Keep that record fixed for these samples.
    let anchor = (a.policy == Policy::Approval).then(|| {
        pigeon_core::approval::purpose(target.as_str().unwrap(), &hash("sample approval"))
    });
    Ok(purpose(
        a,
        &digest(a, caller, &target, &a.bound(&change), anchor.as_deref()),
    ))
}

#[test]
fn console_write_actions_each_have_a_handler_and_policy() {
    const OWNERS: &[&str] = &[
        "secrets",
        "digitalocean",
        "data-ingest",
        "proxy",
        "linked",
        "instances",
        "console",
        "apple",
        "users",
    ];
    let mut ids = std::collections::BTreeSet::new();
    for a in ACTIONS {
        assert!(ids.insert(a.id), "{} twice", a.id);
        assert!(!a.title.is_empty(), "{}", a.id);
        match a.handler {
            Handler::Capability(name) => {
                assert!(OWNERS.contains(&name), "{}: {name}", a.id);
                assert_ne!(a.policy, Policy::ToolGate, "{}", a.id);
            }
            Handler::Tool(tool) => {
                assert!(!tool.is_empty());
                assert_eq!(
                    a.policy,
                    Policy::ToolGate,
                    "{} goes through MCP's gate",
                    a.id
                );
            }
        }
        for (step, word) in [(Step::Begin, "begin"), (Step::Finish, "finish")] {
            let path = format!("/console/write/{}/{word}", a.id);
            assert_eq!(route(&path), Some((a, step)), "{path}");
            assert_eq!(
                pigeon_capabilities::console::Post::route(&path),
                Some(pigeon_capabilities::console::Post::Write)
            );
        }
    }
    for gone in [
        "/console/write/nope/begin",
        "/console/write/secret-set/go",
        "/console/write/secret-set",
    ] {
        assert_eq!(route(gone), None, "{gone}");
        assert_eq!(
            pigeon_capabilities::console::Post::route(gone),
            None,
            "{gone}"
        );
    }
    // Every write the redesign names.
    for id in [
        "secret-set",
        "token-issue",
        "token-revoke",
        "linked-unlink",
        "instance-put",
        "visitor-invite",
        "visitor-revoke",
        "approval-approve",
        "approval-deny",
        "land-approve",
        "model-defaults",
        "agents-config",
        "site-rollback",
        "site-deploy",
        "apple-adopt",
        "apple-identity",
    ] {
        assert!(action(id).is_some(), "{id}");
    }
    // Rollback and deploy run the sites tools through the same policy gate as MCP.
    assert_eq!(
        action("site-rollback").unwrap().handler,
        Handler::Tool("site_rollback")
    );
    assert_eq!(
        action("site-deploy").unwrap().handler,
        Handler::Tool("site_deploy")
    );
    assert_eq!(
        action("model-defaults").unwrap().handler,
        Handler::Tool("ai_agents_models")
    );
    assert_eq!(action("approval-approve").unwrap().policy, Policy::Approval);
    // Destructive: the dialog's danger button.
    let destructive: Vec<&str> = ACTIONS
        .iter()
        .filter(|a| a.destructive)
        .map(|a| a.id)
        .collect();
    for id in [
        "token-revoke",
        "linked-unlink",
        "site-rollback",
        "visitor-revoke",
        "passkey-remove",
        "app-disconnect",
        "app-group-disconnect",
        "user-remove",
        "run-stop",
        "land-cancel",
        "grant-revoke",
    ] {
        assert!(destructive.contains(&id), "{id} is destructive");
    }
    for id in [
        "secret-set",
        "token-issue",
        "instance-put",
        "approval-approve",
        "site-deploy",
    ] {
        assert!(!destructive.contains(&id), "{id} is not destructive");
    }
    // Revoking a delegation (docs/plans/approval-delegation.md): the console's own write, made
    // with the person's passkey bound to the grant's id; never by an app's bearer, never a card.
    let revoke = action("grant-revoke").unwrap();
    assert_eq!(revoke.handler, Handler::Capability("console"));
    assert_eq!(revoke.policy, Policy::Passkey);
    assert!(!revoke.by_bearer, "an app never revokes a delegation");
    assert!(revoke.card.is_none(), "a one-click write, not a card's");
    assert!(
        bound_purpose("grant-revoke", "u1", json!("g1"), Value::Null, Step::Begin).unwrap()
            != bound_purpose("grant-revoke", "u1", json!("g2"), Value::Null, Step::Begin).unwrap(),
        "the passkey is bound to the grant"
    );
    // Exactly what the iOS app makes may come from it by bearer (bearer parity).
    let bearer: Vec<&str> = ACTIONS
        .iter()
        .filter(|a| a.by_bearer)
        .map(|a| a.id)
        .collect();
    assert_eq!(bearer, APP_WRITES);
}

/// Every write the iOS app makes, in [`ACTIONS`] order (the mock-up's "Ops each screen uses").
const APP_WRITES: &[&str] = &[
    "secret-set",
    "token-issue",
    "token-revoke",
    "linked-unlink",
    "instance-put",
    "visitor-invite",
    "visitor-revoke",
    "passkey-remove",
    "app-disconnect",
    "invite",
    "land-approve",
    "approval-approve",
    "approval-deny",
    "card-approve",
    "model-defaults",
    "agents-config",
    "site-rollback",
    "site-deploy",
    "run-stop",
    "run-note",
    "run-extend",
    "land-cancel",
];

/// The iOS app's `secret-set` by bearer: `/console/write/secret-set/{begin,finish}` with
/// `{target, change: {digest | value}}` binds begin and finish to one purpose for the person the
/// app acts for, and to nobody else's passkey or another value; writes outside the bearer
/// allowance are refused by bearer at their own route.
#[test]
fn console_bearer_secret_set_binds_the_person_and_value() {
    let (a, step) = route("/console/write/secret-set/begin").unwrap();
    assert_eq!((a.id, step), ("secret-set", Step::Begin));
    assert!(a.by_bearer);
    let (a, step) = route("/console/write/secret-set/finish").unwrap();
    assert_eq!((a.id, step), ("secret-set", Step::Finish));

    let begin = |caller: &str, value: &str| {
        bound_purpose(
            "secret-set",
            caller,
            json!("X"),
            json!({ "digest": hash(value) }),
            Step::Begin,
        )
        .unwrap()
    };
    let finish = |caller: &str, value: &str| {
        bound_purpose(
            "secret-set",
            caller,
            json!("X"),
            json!({ "value": value }),
            Step::Finish,
        )
        .unwrap()
    };
    assert_eq!(begin("person-a", "v"), finish("person-a", "v"));
    assert!(begin("person-a", "v").starts_with("console:write:secret-set:"));
    assert_ne!(
        begin("person-a", "v"),
        finish("alex", "v"),
        "another person"
    );
    assert_ne!(
        begin("person-a", "v"),
        finish("person-a", "w"),
        "another value"
    );
    assert_ne!(
        begin("person-a", "v"),
        bound_purpose(
            "secret-set",
            "person-a",
            json!("Y"),
            json!({ "value": "v" }),
            Step::Finish
        )
        .unwrap(),
        "another secret"
    );

    // The writes the app does not make keep needing the console's own session.
    for id in ["land-approval", "apple-adopt", "apple-identity"] {
        let (a, _) = route(&format!("/console/write/{id}/begin")).unwrap();
        assert!(!a.by_bearer, "{id} is not allowed by bearer");
    }
}

/// Bearer parity: the iOS app reads through `/app/op` and writes through
/// `/console/write/<action>/{begin,finish}` by bearer, exactly as the person it acts for would
/// from the console. Every app write binds the same purpose for the same person, target and
/// change (the purpose has no input for how the person was found), and none for another
/// person; the cookie still needs this site's Origin; a bearer read meets the same allowlist
/// and instance binding.
#[test]
fn console_app_bearer_parity() {
    use pigeon_capabilities::console::session::{admitted, bearer};
    use pigeon_capabilities::console::{Post, app_person};
    use pigeon_capabilities::users::Caller;

    // Writes: a valid target and change (begin, finish) for every write the app makes.
    let release = format!("release-{}", "a".repeat(43));
    let site = json!({ "instance": "blog", "site": "blog", "host": "blog.example.org" });
    let same = |v: Value| (v.clone(), v);
    let samples: Vec<(&str, Value, (Value, Value))> = vec![
        (
            "secret-set",
            json!("X"),
            (json!({ "digest": hash("v") }), json!({ "value": "v" })),
        ),
        ("token-issue", json!("laptop"), same(json!({ "days": 30 }))),
        ("token-revoke", json!("abcdefghijkl"), same(json!({}))),
        ("linked-unlink", json!("blog"), same(json!({}))),
        (
            "instance-put",
            json!("blog"),
            same(json!({ "record": "{\"id\":\"blog\"}" })),
        ),
        (
            "visitor-invite",
            site.clone(),
            same(json!({ "name": "Lee" })),
        ),
        ("visitor-revoke", site, same(json!({ "user": "u1" }))),
        ("passkey-remove", json!("k1"), same(json!({}))),
        ("app-disconnect", json!("app1"), same(json!({}))),
        ("invite", json!("Sam Ito"), same(json!({}))),
        ("land-approve", json!("l1"), same(json!({}))),
        ("approval-approve", json!("a1"), same(json!({}))),
        ("approval-deny", json!("a1"), same(json!({}))),
        (
            "card-approve",
            json!("c1"),
            (
                json!({ "values": { "0": { "digest": hash("v") } } }),
                json!({ "values": { "0": { "value": "v" } } }),
            ),
        ),
        (
            "model-defaults",
            Value::Null,
            same(json!({ "set": { "executor": "m" } })),
        ),
        (
            "agents-config",
            Value::Null,
            same(json!({ "max_live_runs": 2 })),
        ),
        (
            "site-rollback",
            json!("blog"),
            same(json!({ "release": release })),
        ),
        ("site-deploy", json!("blog"), same(json!({ "rev": "main" }))),
        ("run-stop", json!("r1"), same(json!({}))),
        ("run-note", json!("r1"), same(json!({ "text": "hi" }))),
        ("run-extend", json!("r1"), same(json!({ "turns": 5 }))),
        ("land-cancel", json!("l1"), same(json!({}))),
    ];
    let ids: Vec<&str> = samples.iter().map(|(id, ..)| *id).collect();
    assert_eq!(ids, APP_WRITES);
    for (id, target, (begun, finished)) in samples {
        let a = action(id).unwrap();
        assert!(a.by_bearer, "{id}");
        let p = |who: &str, change: &Value, step| {
            bound_purpose(id, who, target.clone(), change.clone(), step).unwrap()
        };
        // Begun by bearer and finished from the console (or the other way): one purpose.
        let begin = p("person-a", &begun, Step::Begin);
        assert_eq!(begin, p("person-a", &finished, Step::Finish), "{id}");
        assert!(begin.starts_with(&format!("console:write:{id}:")), "{id}");
        // A bearer for another person finds no challenge begun for this one.
        assert_ne!(begin, p("alex", &finished, Step::Finish), "{id}");
        // A tool write still goes through MCP's policy gate, whoever starts it.
        if let Handler::Tool(_) = a.handler {
            assert_eq!(a.policy, Policy::ToolGate, "{id}");
        }
    }
    for gone in ["land-approval", "apple-adopt", "apple-identity"] {
        assert!(!action(gone).unwrap().by_bearer, "{gone}");
    }

    // The person is the one the app's OAuth token acts for, and only a person.
    let user =
        |id: &str, kind: &str| json!({ "id": id, "kind": kind, "name": id, "created_at": 0 });
    let caller = |acting: Value| -> Caller {
        serde_json::from_value(json!({ "user": user("ios", "service"), "acting_for": acting }))
            .unwrap()
    };
    assert_eq!(
        app_person(caller(user("person-a", "standard"))).map(|u| u.id),
        Some("person-a".into())
    );
    assert!(app_person(caller(Value::Null)).is_none(), "acts for no one");
    assert!(
        app_person(caller(user("bot", "service"))).is_none(),
        "acts for a service user"
    );

    // Which POSTs take a bearer: the reads and the writes, never signing in or out.
    for (path, yes) in [
        ("/app/op", true),
        ("/console/write/secret-set/begin", true),
        ("/console/write/card-approve/begin", true),
        ("/console/write/card-approve/finish", true),
        ("/console/write/land-approval/finish", true),
        ("/console/sign-in/begin", false),
        ("/console/sign-in/finish", false),
        ("/console/sign-out", false),
    ] {
        assert_eq!(Post::route(path).unwrap().takes_bearer(), yes, "{path}");
    }
    assert_eq!(bearer(Some("Bearer  t0k ")), Some("t0k"));
    for no in [None, Some("Bearer "), Some("Basic dTpw"), Some("bearer t")] {
        assert_eq!(bearer(no), None, "{no:?}");
    }

    // CSRF: a cookie request still needs this site's Origin; a bearer one needs none. Both are
    // JSON only.
    let host = "platform.pigeon.dev";
    let json_type = Some("application/json");
    assert!(admitted(
        Some("https://platform.pigeon.dev"),
        host,
        json_type,
        false
    ));
    for origin in [None, Some("https://evil.example"), Some("null")] {
        assert!(!admitted(origin, host, json_type, false), "{origin:?}");
        assert!(admitted(origin, host, json_type, true), "{origin:?}");
    }
    for by_bearer in [false, true] {
        assert!(!admitted(
            Some("https://platform.pigeon.dev"),
            host,
            Some("text/plain"),
            by_bearer
        ));
    }

    // Reads: the one allowlist, whoever asks; no op or argument more for the app.
    for op in [
        "instances_list",
        "console_manifest",
        "app_inbox",
        "app_cards",
    ] {
        assert!(allowed(op, &json!({})), "{op}");
    }
    assert_eq!(read_keys("app_cards"), Some(["space"].as_slice()));
    assert!(allowed("app_cards", &json!({ "space": "blog" })));
    assert!(!allowed("app_cards", &json!({ "instance": "blog" })));
    assert!(allowed("console_manifest", &json!({ "instance": "blog" })));
    assert!(!allowed("ios_releases", &json!({})), "not a console read");
    assert!(!allowed("site_rollback", &json!({ "instance": "blog" })));
    assert!(!allowed("instances_list", &json!({ "extra": 1 })));
    assert!(!allowed(
        "console_manifest",
        &json!({ "instance": "blog", "x": 1 })
    ));
    // And the same instance binding: a bound read cannot widen past its record.
    let record: pigeon_capabilities::instances::record::Instance = serde_json::from_value(json!({
        "id": "blog", "title": "Blog", "account": { "kind": "home" },
        "data": { "read": { "state": "enabled", "store": "scaleway:archive", "bucket": "blog-assets" } },
    }))
    .unwrap();
    let bind = |tool: &str, args: Value| {
        pigeon_capabilities::instances::tools::bind_global("blog", Some(&record), tool, &args)
    };
    assert!(INSTANCE_OPS.contains(&"data_read_list_objects"));
    assert!(bind("data_read_list_objects", json!({ "instance": "blog" })).is_ok());
    assert!(
        bind(
            "data_read_list_objects",
            json!({ "instance": "blog", "bucket": "other" })
        )
        .is_err()
    );
    assert!(
        bind("source_read_file", json!({ "instance": "blog" })).is_err(),
        "source is off"
    );
}

/// Who may manage people (docs/plans/capability-scoping.md, "Platform admin"): one's own
/// passkey, or anyone's as an admin, never a last one; only an admin invites, disconnects an
/// app or changes a role, and the last admin stays one. The console's writes for these are the
/// `users` capability's, which asks the same rules as the MCP tools at `begin` and `finish`;
/// the iOS app makes them by bearer as its person, under the same rules.
#[test]
fn console_people_admin_rules() {
    use pigeon_capabilities::users::{
        Caller, LAST_ADMIN, LAST_PASSKEY, User, admin_only, passkey_removal, person_of, role_change,
    };

    // Each people write is made by `users`, not the console's plumbing.
    for id in [
        "passkey-remove",
        "app-disconnect",
        "app-group-disconnect",
        "invite",
        "person-admin",
    ] {
        let a = action(id).unwrap();
        assert_eq!(a.handler, Handler::Capability("users"), "{id}");
        assert_eq!(a.policy, Policy::Passkey, "{id}");
    }
    // Making admins is the console's only: the app does not.
    assert!(!action("person-admin").unwrap().by_bearer);
    for id in ["passkey-remove", "app-disconnect", "invite"] {
        assert!(action(id).unwrap().by_bearer, "{id}");
    }

    // passkey-remove: your own, with another left.
    assert_eq!(passkey_removal("person-a", false, "person-a", 2), Ok(()));
    // Someone else's, as a member (standard user who is not an admin): refused.
    let refused = passkey_removal("sam", false, "person-a", 2).unwrap_err();
    assert!(refused.contains("only an admin"), "{refused}");
    // Someone else's, as an admin: allowed.
    assert_eq!(passkey_removal("person-a", true, "sam", 2), Ok(()));
    // Nobody's last, not even an admin's own or by an admin.
    assert_eq!(
        passkey_removal("person-a", true, "person-a", 1).unwrap_err(),
        LAST_PASSKEY
    );
    assert_eq!(
        passkey_removal("person-a", true, "sam", 1).unwrap_err(),
        LAST_PASSKEY
    );
    // A member is refused another's last passkey for not being an admin first.
    assert!(
        passkey_removal("sam", false, "person-a", 1)
            .unwrap_err()
            .contains("only an admin")
    );

    // invite, app-disconnect, users_remove, oauth_revoke: an admin's only.
    assert_eq!(admin_only(true, "invite a person"), Ok(()));
    assert_eq!(
        admin_only(false, "invite a person").unwrap_err(),
        "only an admin can invite a person"
    );

    // person-admin / users_admin: the last admin stays one; more may be made, and one of two
    // may step down.
    let one = ["person-a".to_string()];
    let two = ["person-a".to_string(), "sam".to_string()];
    assert_eq!(role_change(&one, "sam", true), Ok(()));
    assert_eq!(
        role_change(&one, "person-a", false).unwrap_err(),
        LAST_ADMIN
    );
    assert_eq!(role_change(&one, "person-a", true), Ok(()));
    assert_eq!(role_change(&two, "person-a", false), Ok(()));
    assert_eq!(
        role_change(&one, "sam", false),
        Ok(()),
        "a member made a member"
    );

    // The person a caller acts as: a person themselves, or the person an app acts for; an app
    // acting for no one is no person, so it is no admin and owns no passkey.
    let user = |id: &str, kind: &str| User {
        id: id.into(),
        kind: kind.into(),
        name: id.into(),
        created_at: 0,
    };
    let me = Caller {
        user: user("person-a", "standard"),
        acting_for: None,
        run: None,
    };
    assert_eq!(person_of(&me).unwrap().id, "person-a");
    let app = Caller {
        user: user("ios", "service"),
        acting_for: Some(user("person-a", "standard")),
        run: None,
    };
    assert_eq!(person_of(&app).unwrap().id, "person-a");
    let loose = Caller {
        user: user("ios", "service"),
        acting_for: None,
        run: None,
    };
    assert!(person_of(&loose).is_none());

    // The change person-admin takes: {admin} as a boolean, and nothing else.
    let a = action("person-admin").unwrap();
    assert!(a.target(&json!("u_sam")).is_ok());
    assert_eq!(
        a.change(&json!({ "admin": true }), Step::Begin),
        Ok(json!({ "admin": true }))
    );
    assert!(a.change(&json!({ "admin": "yes" }), Step::Begin).is_err());
    assert!(a.change(&json!({}), Step::Begin).is_err());
    assert!(
        a.change(&json!({ "admin": true, "role": "x" }), Step::Begin)
            .is_err()
    );
    // Bound to the exact change: making and unmaking are different purposes.
    assert_ne!(
        bound_purpose(
            "person-admin",
            "person-a",
            json!("u_sam"),
            json!({ "admin": true }),
            Step::Begin
        ),
        bound_purpose(
            "person-admin",
            "person-a",
            json!("u_sam"),
            json!({ "admin": false }),
            Step::Begin
        ),
    );
}

/// Removing a person (Access › People's Remove, `users_remove`): only an admin may, never
/// themselves, and never the last admin. The console's `user-remove` is a `users` write like
/// `person-admin`: console only, passkey-bound to the caller and target at `begin` and `finish`
/// alike, its rules asked at both. Removal deletes the person's passkeys, sessions, roles and
/// tokens, disconnects the apps acting for them, and leaves everyone else's rows.
#[test]
fn console_user_remove() {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::membership::{Need, write_need};
    use pigeon_capabilities::users::{
        LAST_ADMIN, MIGRATIONS, REMOVE_USER, SELF_REMOVAL, Users, person_removal, removal_lines,
    };

    // The action: the `users` capability's, behind the person's passkey, a danger dialog, and
    // the console's only (the iOS app does not remove people).
    let a = action("user-remove").unwrap();
    assert_eq!(a.handler, Handler::Capability("users"));
    assert_eq!(a.policy, Policy::Passkey);
    assert!(a.destructive);
    assert!(!a.by_bearer);
    assert_eq!(write_need(a, &json!("u_sam")), Need::Own);
    for (path, step) in [
        ("/console/write/user-remove/begin", Step::Begin),
        ("/console/write/user-remove/finish", Step::Finish),
    ] {
        assert_eq!(route(path), Some((a, step)), "{path}");
    }
    // Parity with the other writes: begin and finish bind one purpose for the same caller and
    // target, and none for another caller or another person.
    let p = |caller: &str, target: &str, step| {
        bound_purpose("user-remove", caller, json!(target), json!({}), step).unwrap()
    };
    let begun = p("person-a", "u_sam", Step::Begin);
    assert!(begun.starts_with("console:write:user-remove:"));
    assert_eq!(begun, p("person-a", " u_sam ", Step::Finish));
    assert_ne!(begun, p("rowan", "u_sam", Step::Finish), "another caller");
    assert_ne!(
        begun,
        p("person-a", "u_kai", Step::Finish),
        "another person"
    );
    assert_ne!(
        begun,
        bound_purpose(
            "passkey-remove",
            "person-a",
            json!("u_sam"),
            json!({}),
            Step::Finish
        )
        .unwrap(),
        "another action"
    );
    assert!(a.target(&json!("u sam")).is_err());
    assert!(a.change(&json!({ "admin": true }), Step::Begin).is_err());

    // The rules, the same for the tool and the console.
    let one = ["person-a".to_string()];
    let two = ["person-a".to_string(), "rowan".to_string()];
    let refused = person_removal("sam", false, &one, "kai").unwrap_err();
    assert!(refused.contains("only an admin"), "{refused}");
    assert!(
        person_removal("sam", false, &one, "person-a")
            .unwrap_err()
            .contains("only an admin")
    );
    assert_eq!(person_removal("person-a", true, &one, "sam"), Ok(()));
    assert_eq!(
        person_removal("person-a", true, &one, "person-a").unwrap_err(),
        SELF_REMOVAL
    );
    assert_eq!(
        person_removal("person-a", true, &two, "person-a").unwrap_err(),
        SELF_REMOVAL,
        "not even with another admin left"
    );
    assert_eq!(person_removal("person-a", true, &two, "rowan"), Ok(()));
    // The last admin stays: the remover is an admin, so this is a race (`begin` saw two), which
    // `finish` and the Directory's own check catch.
    assert_eq!(
        person_removal("rowan", true, &one, "person-a").unwrap_err(),
        LAST_ADMIN
    );

    // The tools: removing, and seeing what removing would delete first.
    let tools = Users { host: "h".into() }.tools();
    let tool = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    let remove = tool("users_remove").description;
    for word in ["Only an admin", "last admin", "themselves", "disconnected"] {
        assert!(remove.contains(word), "users_remove: {word}");
    }
    assert_eq!(
        tool("users_remove_preview").input_schema["required"],
        json!(["id"])
    );

    // What goes, on the Directory's real schema: Sam's passkeys, sessions, roles, tokens, push
    // registrations and the link and tokens of the app acting for him; not Person A's or Kai's,
    // and not the app itself, which acts for no one after.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for m in MIGRATIONS {
        db.execute_batch(m).unwrap();
    }
    let run = |sql: &str| db.execute_batch(sql).unwrap();
    run("INSERT INTO users (id, kind, name, created_at, role) VALUES
           ('person-a', 'standard', 'Person A', 1, 'admin'),
           ('sam', 'standard', 'Sam', 2, NULL),
           ('kai', 'standard', 'Kai', 3, NULL),
           ('app', 'service', 'Claude', 4, NULL),
           ('kai_app', 'service', 'Agent', 5, NULL)");
    run(
        "INSERT INTO passkeys (id, user_id, point, sign_count, name, created_at) VALUES
           ('k1', 'sam', 'p', 0, 'Phone', 1), ('k2', 'sam', 'p', 0, 'Key', 1),
           ('k3', 'person-a', 'p', 0, 'Mac', 1), ('k4', 'kai', 'p', 0, 'Pixel', 1)",
    );
    run(
        "INSERT INTO sessions (hash, user_id, created_at, last_seen_at) VALUES
           ('s1', 'sam', 1, 1), ('s2', 'person-a', 1, 1)",
    );
    run("INSERT INTO members (instance, person_id, role) VALUES
           ('sandbox', 'sam', 'owner'), ('pigeon.dev', 'sam', 'viewer'),
           ('pigeon.dev', 'kai', 'operator')");
    run(
        "INSERT INTO links (service_user_id, standard_user_id, approved_at, approved_with) VALUES
           ('app', 'sam', 1, 'k1'), ('kai_app', 'kai', 1, 'k4')",
    );
    run(
        "INSERT INTO oauth_clients (id, name, redirect_uris, service_user_id, created_at) VALUES
           ('c1', 'Claude', '[]', 'app', 1)",
    );
    run("INSERT INTO oauth_tokens (hash, kind, client_id, service_user_id, expires_at, created_at) VALUES
           ('t1', 'access', 'c1', 'app', 9, 1), ('t2', 'refresh', 'c1', 'app', 9, 1),
           ('t3', 'proxy', NULL, 'sam', 9, 1), ('t4', 'access', NULL, 'kai_app', 9, 1)");
    run("INSERT INTO apns_devices (id, app, person_id, service_user_id, token, environment, created_at) VALUES
           ('d1', 'ios', 'sam', 'app', 'x', 'prod', 1), ('d2', 'ios', 'kai', 'kai_app', 'y', 'prod', 1)");
    run("INSERT INTO enrolments (code, user_id, expires_at) VALUES ('e1', 'sam', 9)");
    for q in REMOVE_USER {
        let n = q.matches('?').count();
        db.execute(q, rusqlite::params_from_iter(vec!["sam"; n]))
            .unwrap();
    }
    let ids = |sql: &str| -> Vec<String> {
        let mut q = db.prepare(sql).unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        ids("SELECT id FROM users ORDER BY id"),
        ["app", "kai", "kai_app", "person-a"]
    );
    assert_eq!(ids("SELECT id FROM passkeys ORDER BY id"), ["k3", "k4"]);
    assert_eq!(ids("SELECT hash FROM sessions"), ["s2"]);
    assert_eq!(
        ids("SELECT person_id || '@' || instance FROM members"),
        ["kai@pigeon.dev"]
    );
    assert_eq!(ids("SELECT service_user_id FROM links"), ["kai_app"]);
    assert_eq!(ids("SELECT hash FROM oauth_tokens"), ["t4"]);
    assert_eq!(ids("SELECT id FROM oauth_clients"), ["c1"], "the app stays");
    assert_eq!(ids("SELECT id FROM apns_devices"), ["d2"]);
    assert!(ids("SELECT code FROM enrolments").is_empty());

    // The dialog's lines: what goes, counted, and that it cannot be undone.
    let lines = removal_lines(&json!({
        "user": { "id": "sam", "kind": "standard", "name": "Sam Ito", "created_at": 2 },
        "admin": false, "passkeys": 2, "sessions": 1, "tokens": 1,
        "roles": [{ "instance": "pigeon.dev", "role": "viewer" }, { "instance": "sandbox", "role": "owner" }],
        "last_owner_of": ["sandbox"],
        "apps": [{ "id": "app", "name": "Claude", "kind": "app", "tokens": 2 }],
    }));
    assert_eq!(
        lines,
        [
            "Sam Ito is removed and can no longer sign in or approve.",
            "Deletes 2 passkeys.",
            "Ends 1 console session.",
            "Removes their roles: pigeon.dev (viewer), sandbox (owner).",
            "They are the last owner of sandbox; admins stay owners there.",
            "Disconnects 1 app acting for them, revoking their tokens: Claude.",
            "Revokes 1 token they hold.",
            "This cannot be undone.",
        ]
    );

    // Access › People: Remove for an admin, never on one's own row nor for the last admin,
    // proposed as a card on Home (docs/plans/console-approvals-home.md), approved there with the
    // passkey.
    let view = include_str!("../../src/capabilities/src/console/web/views/access.js");
    for needle in [
        "action: \"user-remove\"",
        "title: \"Remove person\", danger: true",
        "const compose = shell.cards.compose;",
        "This cannot be undone.",
        "meAdmin && !p.me",
        "p.admin && admins <= 1",
    ] {
        assert!(view.contains(needle), "access.js: {needle}");
    }
}

/// Apps acting for a person (`delegates`): the platform's clients and service users as they
/// are live, rolled up one per real app and person; an app disconnected as one, on the
/// Directory's real schema, leaving its other people's, its proxy tokens and its clients; a
/// person's removal still clearing everything; the clean-up plan's checks; and Access › People's
/// data and view.
#[test]
fn console_app_delegates() {
    use pigeon_capabilities::delegates::{
        self as d, DISCONNECT_GRANT, GRANTS_SQL, Grant, app_of, app_with, group, still_members,
    };
    use pigeon_capabilities::users::{MIGRATIONS, REMOVE_USER, disconnect_lines, removal_lines};

    // The live platform's 18 service users, as `oauth_clients` and `users_list` answered on
    // 26 November (Person A is `w`): (id, name, redirect URI or none, service id, linked).
    let ios = "https://platform.pigeon.dev/app/oauth";
    type Row<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>, bool);
    let rows: [Row; 18] = [
        ("pj7dM_Jf7VnquzzOXnea2v", "Claude", None, None, false),
        ("3IQ5uYePQwgzxNxk7QUoU8", "probe", None, None, false),
        (
            "Zn1_T1mNC90uA4yAG7lb6n",
            "Cloudflare MCP Portal",
            Some(
                "https://dash.cloudflare.com/4f94/one/access-controls/ai-controls/mcp-server/oauth-callback/pigeon",
            ),
            None,
            true,
        ),
        (
            "S7J12_Q6DL9PT5ZBP0qSG2",
            "Cloudflare MCP Portal",
            Some("https://mcp.pigeon.dev/servers-callback"),
            None,
            true,
        ),
        (
            "7J_ufHKtBGlOJQmJDChv71",
            "Claude",
            Some("https://claude.ai/api/mcp/auth_callback"),
            None,
            true,
        ),
        (
            "ncLywA4Jiv2pH_Kyf4L1I0",
            "Pigeon planner",
            None,
            Some("ai-agent:planner"),
            true,
        ),
        (
            "IHxWvKcYpS_JkIRYQR8UOd",
            "Pigeon executor",
            None,
            Some("ai-agent:executor"),
            true,
        ),
        (
            "fDg0dvKXY2HcmYia6BgsuJ",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "ltBeEvXJ9i5AZecpvCtlQu",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "4mZ5esml0A6a-2dllvvoke",
            "x",
            Some("https://chatgpt.com/connector_platform_oauth_redirect"),
            None,
            false,
        ),
        (
            "sL---g8C_wojNooXL_3bMz",
            "Codex",
            Some("http://127.0.0.1:59061/callback/j9pVkEBFs4kI"),
            None,
            true,
        ),
        (
            "ohF3WqOpr2_-g5HbhjeNqq",
            "Pigeon ChatGPT connectivity probe (no sign-in)",
            Some("https://chatgpt.com/connector_platform_oauth_redirect"),
            None,
            false,
        ),
        (
            "-IxPdyQgcA7Vw6TjDcdWm_",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "8Rdkjl0eb1gkqhV2Ys2fob",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "BykU0BgsA2eAHshI89ci2O",
            "ChatGPT",
            Some("https://chatgpt.com/connector/oauth/WJXcr2Iya52_"),
            None,
            true,
        ),
        (
            "JioMsMHqiQ5Pa4tPb7zow4",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "LGJ-TWs8KQPqgBiT6KiOWL",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
        (
            "CExKpvhCUjT6H9L8S3fVoW",
            "Pigeon for iOS",
            Some(ios),
            None,
            true,
        ),
    ];
    let grants: Vec<Grant> = rows
        .iter()
        .enumerate()
        .map(|(i, (id, name, uri, key, linked))| {
            Grant::from_row(&json!({
                "id": id, "name": name, "created_at": i as i64,
                "client_id": uri.map(|_| format!("c{i}")),
                "redirect_uris": uri.map(|u| json!([u]).to_string()),
                "service_key": key, "person": linked.then_some("w"),
                "linked_at": linked.then_some(100 + i as i64),
                "tokens": 1, "last_used_at": 1000 + i as i64,
            }))
        })
        .collect();

    // How each one is told: redirect host, name with a known path or loopback, service id.
    let by = |id: &str| app_of(grants.iter().find(|g| g.id == id).unwrap());
    assert_eq!(by("7J_ufHKtBGlOJQmJDChv71").by, "redirect");
    assert_eq!(
        by("sL---g8C_wojNooXL_3bMz").key,
        "openai",
        "Codex: loopback, by name"
    );
    assert_eq!(by("sL---g8C_wojNooXL_3bMz").by, "name");
    assert_eq!(by("S7J12_Q6DL9PT5ZBP0qSG2").key, "cloudflare-portal");
    assert_eq!(by("ncLywA4Jiv2pH_Kyf4L1I0").role.unwrap().id, "planner");
    assert_eq!(by("IHxWvKcYpS_JkIRYQR8UOd").by, "service id");
    // `x` registered with ChatGPT's callback: OpenAI's, not Grokbot (grok.com).
    assert_eq!(by("4mZ5esml0A6a-2dllvvoke").key, "openai");
    assert_eq!(
        by("pj7dM_Jf7VnquzzOXnea2v").key,
        "claude",
        "a revoked client's leftover"
    );
    assert_eq!(by("pj7dM_Jf7VnquzzOXnea2v").by, "name");
    assert_eq!(grants[0].kind(), "leftover");
    assert_eq!(by("3IQ5uYePQwgzxNxk7QUoU8").key, "name:probe");
    // A name alone never claims a known app when the client redirects to a host of its own.
    let impostor = Grant::from_row(&json!({
        "id": "i", "name": "ChatGPT", "client_id": "ci",
        "redirect_uris": "[\"https://chatgpt.example.net/cb\"]",
    }));
    assert_eq!(app_of(&impostor).key, "host:chatgpt.example.net");
    let grok = Grant::from_row(&json!({
        "id": "g", "name": "Grok", "client_id": "cg",
        "redirect_uris": "[\"https://grok.com/connectors-oauth-exchange-code/\"]",
    }));
    assert_eq!(app_of(&grok).label, "Grokbot");

    // Person A's 14 grants are 6 apps; the 4 acting for no one, 3 entries.
    let apps = group(&grants);
    let home_a: Vec<(&str, i64)> = apps
        .iter()
        .filter(|a| a["person"] == "w")
        .map(|a| (a["label"].as_str().unwrap(), a["clients"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        home_a,
        [
            ("AI Gateway", 2),
            ("Claude", 1),
            ("Cloudflare MCP Portal", 2),
            ("OpenAI", 2),
            ("Pigeon for iOS", 7),
        ]
        .iter()
        .map(|(l, n)| (*l, *n))
        .collect::<Vec<_>>()
    );
    let gateway = apps.iter().find(|a| a["app"] == "ai-gateway").unwrap();
    assert_eq!(gateway["roles"][0]["id"], "planner");
    assert_eq!(gateway["roles"][1]["id"], "executor");
    assert!(
        gateway["roles"][0]["note"]
            .as_str()
            .unwrap()
            .contains("land")
    );
    assert_eq!(gateway["kinds"], json!(["service"]));
    let ios_app = apps.iter().find(|a| a["app"] == "pigeon-ios").unwrap();
    assert_eq!(ios_app["tokens"], 7);
    assert_eq!(ios_app["last_used_at"], 1017);
    assert_eq!(
        ios_app["members"][0]["id"], "CExKpvhCUjT6H9L8S3fVoW",
        "newest first"
    );
    let none: Vec<&str> = apps
        .iter()
        .filter(|a| a["person"].is_null())
        .map(|a| a["label"].as_str().unwrap())
        .collect();
    assert_eq!(none, ["Claude", "OpenAI", "probe"]);

    // An admin's override wins: one of the known apps, or its own entry.
    let mut moved = grants[1].clone();
    moved.app_override = Some("grokbot".into());
    assert_eq!(app_of(&moved).label, "Grokbot");
    assert_eq!(app_of(&moved).by, "override");
    moved.app_override = Some("own".into());
    assert_eq!(app_of(&moved).key, "own:3IQ5uYePQwgzxNxk7QUoU8");
    assert!(d::override_allowed("openai") && !d::override_allowed("nope"));

    // Disconnecting the app as the dialog listed it: a client that joined since stays.
    let openai = app_with(&apps, "BykU0BgsA2eAHshI89ci2O").unwrap();
    assert_eq!(
        still_members(openai, &["sL---g8C_wojNooXL_3bMz".into(), "gone".into()]),
        ["sL---g8C_wojNooXL_3bMz"]
    );
    let lines = disconnect_lines(
        openai,
        &[
            "BykU0BgsA2eAHshI89ci2O".into(),
            "sL---g8C_wojNooXL_3bMz".into(),
        ],
    );
    assert_eq!(lines[0], "Disconnects OpenAI: 2 clients of 2 clients.");
    assert!(lines[1].starts_with("ChatGPT (BykU0BgsA2eAHshI89ci2O): revokes 1 live token"));
    // The write: any one client as its target, the clients the dialog showed as its change.
    let a = action("app-group-disconnect").unwrap();
    assert_eq!(a.handler, Handler::Capability("users"));
    assert!(a.destructive && !a.by_bearer);
    assert_eq!(
        a.change(&json!({ "members": ["b", " a", "b"] }), Step::Begin),
        Ok(json!({ "members": ["a", "b"] }))
    );
    for bad in [
        json!({}),
        json!({ "members": [] }),
        json!({ "members": ["a b"] }),
    ] {
        assert!(a.change(&bad, Step::Begin).is_err(), "{bad}");
    }
    assert_ne!(
        bound_purpose(
            "app-group-disconnect",
            "w",
            json!("x"),
            json!({ "members": ["a"] }),
            Step::Begin
        ),
        bound_purpose(
            "app-group-disconnect",
            "w",
            json!("x"),
            json!({ "members": ["a", "b"] }),
            Step::Begin
        ),
        "the passkey covers exactly the clients listed"
    );

    // On the Directory's real schema.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for m in MIGRATIONS {
        db.execute_batch(m).unwrap();
    }
    let run = |sql: &str| db.execute_batch(sql).unwrap();
    run("INSERT INTO users (id, kind, name, created_at, role) VALUES
           ('w', 'standard', 'Person A', 1, 'admin'), ('sam', 'standard', 'Sam', 2, NULL),
           ('gpt', 'service', 'ChatGPT', 3, NULL), ('codex', 'service', 'Codex', 4, NULL),
           ('sam_gpt', 'service', 'ChatGPT', 5, NULL), ('plan', 'service', 'Pigeon planner', 6, NULL),
           ('x', 'service', 'x', 7, NULL)");
    run("INSERT INTO service_ids (access_client_id, user_id) VALUES ('ai-agent:planner', 'plan')");
    run(
        r#"INSERT INTO oauth_clients (id, name, redirect_uris, service_user_id, created_at) VALUES
           ('c1', 'ChatGPT', '["https://chatgpt.com/connector/oauth/a"]', 'gpt', 3),
           ('c2', 'Codex', '["http://127.0.0.1:1/cb"]', 'codex', 4),
           ('c3', 'ChatGPT', '["https://chatgpt.com/connector/oauth/b"]', 'sam_gpt', 5),
           ('c4', 'x', '["https://chatgpt.com/connector_platform_oauth_redirect"]', 'x', 7)"#,
    );
    run("INSERT INTO links (service_user_id, standard_user_id, approved_at, approved_with) VALUES
           ('gpt', 'w', 10, 'k'), ('codex', 'w', 11, 'k'), ('sam_gpt', 'sam', 12, 'k'), ('plan', 'w', 13, 'k')");
    run("INSERT INTO oauth_tokens (hash, kind, client_id, service_user_id, expires_at, created_at) VALUES
           ('t1', 'access', 'c1', 'gpt', 99, 20), ('t2', 'refresh', 'c2', 'codex', 99, 21),
           ('t3', 'access', 'c3', 'sam_gpt', 99, 22), ('t4', 'proxy', NULL, 'gpt', 99, 23),
           ('t5', 'access', 'c2', 'codex', 5, 30)");
    run("INSERT INTO apns_devices (id, app, person_id, service_user_id, token, environment, created_at) VALUES
           ('d1', 'ios', 'w', 'gpt', 'tk', 'prod', 1)");
    let grants_now = |db: &rusqlite::Connection| -> Vec<Grant> {
        let mut q = db.prepare(GRANTS_SQL).unwrap();
        let names: Vec<String> = q.column_names().iter().map(|n| n.to_string()).collect();
        q.query_map([10], |r| {
            let mut o = serde_json::Map::new();
            for (i, n) in names.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(n) => json!(n),
                    rusqlite::types::ValueRef::Real(f) => json!(f),
                    rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                };
                o.insert(n.clone(), v);
            }
            Ok(Grant::from_row(&Value::Object(o)))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let read = grants_now(&db);
    let codex = read.iter().find(|g| g.id == "codex").unwrap();
    assert_eq!(codex.tokens, 1, "live tokens only, at now = 10");
    assert_eq!(
        codex.last_used_at,
        Some(30),
        "the last token issued, live or not"
    );
    assert_eq!(
        read.iter().find(|g| g.id == "gpt").unwrap().tokens,
        1,
        "proxy aside"
    );
    assert_eq!(
        read.iter()
            .find(|g| g.id == "plan")
            .unwrap()
            .service_key
            .as_deref(),
        Some("ai-agent:planner")
    );
    let apps = group(&read);
    let mine = app_with(&apps, "gpt").unwrap();
    assert_eq!(mine["label"], "OpenAI");
    assert_eq!(mine["person"], "w");
    let going = still_members(mine, &["gpt".into(), "codex".into(), "sam_gpt".into()]);
    assert_eq!(
        going,
        ["codex", "gpt"],
        "Sam's ChatGPT is his own grant, not Person A's"
    );
    for id in &going {
        for q in DISCONNECT_GRANT {
            db.execute(q, [id]).unwrap();
        }
    }
    let ids = |sql: &str| -> Vec<String> {
        let mut q = db.prepare(sql).unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        ids("SELECT service_user_id FROM links ORDER BY 1"),
        ["plan", "sam_gpt"]
    );
    assert_eq!(
        ids("SELECT hash FROM oauth_tokens ORDER BY 1"),
        ["t3", "t4"],
        "a person's proxy token stays"
    );
    assert!(ids("SELECT id FROM apns_devices").is_empty());
    assert_eq!(
        ids("SELECT id FROM oauth_clients ORDER BY 1"),
        ["c1", "c2", "c3", "c4"],
        "clients stay"
    );
    let after = group(&grants_now(&db));
    assert_eq!(
        app_with(&after, "gpt").unwrap()["person"],
        Value::Null,
        "now acting for no one"
    );

    // The clean-up plan: what it may name, and its digest moving when a grant changes.
    let read = grants_now(&db);
    assert!(
        d::steps(&json!({}), &read)
            .unwrap_err()
            .contains("changes nothing")
    );
    assert!(d::steps(&json!({ "remove": ["nobody"] }), &read).is_err());
    assert!(d::steps(&json!({ "assign": [{ "id": "x", "app": "nope" }] }), &read).is_err());
    assert!(
        d::steps(
            &json!({ "remove": ["x"], "assign": [{ "id": "x", "app": "own" }] }),
            &read
        )
        .is_err()
    );
    let steps = d::steps(
        &json!({ "remove": ["x", "x"], "assign": [{ "id": "plan", "app": "ai-gateway" }] }),
        &read,
    )
    .unwrap();
    assert_eq!(
        steps,
        [
            d::Step::Remove("x".into()),
            d::Step::Assign("plan".into(), "ai-gateway".into())
        ]
    );
    let lines = d::plan_lines(&steps, &read, &|id| {
        if id == "w" {
            "Person A".into()
        } else {
            id.into()
        }
    });
    assert_eq!(
        lines,
        [
            "Remove x (OAuth app, x), acting for no one, with its 0 live tokens.",
            "Show Pigeon planner (plan) under AI Gateway.",
        ]
    );
    let before = d::payload(&steps, &read);
    let mut relinked = read.clone();
    relinked.iter_mut().find(|g| g.id == "x").unwrap().person = Some("w".into());
    assert_ne!(
        before,
        d::payload(&steps, &relinked),
        "an approval no longer matches"
    );
    let suggested = d::suggest(&read);
    let names: Vec<&str> = suggested["remove"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["gpt", "codex", "x"], "those acting for no one");
    // Applying it: removing a grant as removing a user does, and an override.
    for q in REMOVE_USER {
        db.execute(
            q,
            rusqlite::params_from_iter(vec!["x"; q.matches('?').count()]),
        )
        .unwrap();
    }
    db.execute(d::ASSIGN, rusqlite::params!["plan", "ai-gateway", 50, "w"])
        .unwrap();
    assert!(ids("SELECT id FROM users WHERE id = 'x'").is_empty());
    assert_eq!(
        ids("SELECT id FROM oauth_clients ORDER BY 1"),
        ["c1", "c2", "c3"]
    );
    assert_eq!(
        grants_now(&db)
            .iter()
            .find(|g| g.id == "plan")
            .unwrap()
            .app_override
            .as_deref(),
        Some("ai-gateway")
    );

    // Removing a person still clears everything acting for them, through the same grants; a
    // removed service user takes its override with it.
    for q in REMOVE_USER {
        db.execute(
            q,
            rusqlite::params_from_iter(vec!["w"; q.matches('?').count()]),
        )
        .unwrap();
    }
    assert_eq!(ids("SELECT service_user_id FROM links"), ["sam_gpt"]);
    for q in REMOVE_USER {
        db.execute(
            q,
            rusqlite::params_from_iter(vec!["plan"; q.matches('?').count()]),
        )
        .unwrap();
    }
    assert!(ids("SELECT service_user_id FROM app_assignments").is_empty());
    // The removal dialog names the apps rolled up.
    let lines = removal_lines(&json!({
        "user": { "name": "Person A" }, "passkeys": 1, "sessions": 0, "tokens": 0, "roles": [],
        "apps": [{ "name": "Pigeon for iOS" }, { "name": "Pigeon for iOS" }],
        "app_groups": [
            { "label": "AI Gateway", "clients": 2, "roles": 2 },
            { "label": "Pigeon for iOS", "clients": 7, "roles": 0 },
            { "label": "Claude", "clients": 1, "roles": 0 },
        ],
    }));
    assert!(lines.contains(&"Disconnects 3 apps acting for them, revoking their tokens: AI Gateway (2 roles), Pigeon for iOS (7 clients), Claude.".to_string()), "{lines:?}");

    // Access › People's data: the fixture's apps roll up into its app groups, one per real
    // app and person, and every client in a group is one of its `apps` rows.
    let fixture: Value = serde_json::from_str(include_str!(
        "../../src/capabilities/src/console/web/fixtures/app_people.json"
    ))
    .unwrap();
    let groups = fixture["app_groups"].as_array().unwrap();
    for a in fixture["apps"].as_array().unwrap() {
        let g = app_with(groups, a["id"].as_str().unwrap()).unwrap();
        assert_eq!(g["app"], a["app"], "{a}");
        assert_eq!(g["person"], a["person"], "{a}");
    }
    for g in groups {
        assert_eq!(
            g["clients"].as_u64().unwrap() as usize,
            g["members"].as_array().unwrap().len()
        );
    }
    // And its view: apps in each person's row, the app's clients inside it, those acting for
    // no one at the bottom for an admin, and no Apps page of their own.
    let view = include_str!("../../src/capabilities/src/console/web/views/access.js");
    for needle in [
        "action: \"app-group-disconnect\"",
        "change: { members: ids(a) }",
        "action: \"app-disconnect\"",
        "appsTable(ctx, p.apps",
        "Apps acting for no one",
        "meAdmin && none.length",
        "String(p.apps.length)",
    ] {
        assert!(view.contains(needle), "access.js: {needle}");
    }
    assert!(!view.contains("register(\"access\", \"apps\""));
    let shell = include_str!("../../src/capabilities/src/console/web/shell.js");
    assert!(shell.contains("\"app-group-disconnect\""));
}

/// The role column's migration makes the platform's first person (the oldest standard user)
/// its first admin, and no one else: not a later person, an older agent or a site visitor.
#[test]
fn console_first_admin_migration() {
    use pigeon_capabilities::users::{FIRST_ADMIN, ROLE_COLUMN};
    use rusqlite::Connection;

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE users (id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL)",
    )
    .unwrap();
    for (id, kind, at) in [
        ("agent", "service", 1),
        ("visitor", "site:notes.example.org", 2),
        ("person-a", "standard", 10),
        ("sam", "standard", 20),
    ] {
        db.execute(
            "INSERT INTO users (id, kind, name, created_at) VALUES (?1, ?2, ?1, ?3)",
            rusqlite::params![id, kind, at],
        )
        .unwrap();
    }
    db.execute_batch(ROLE_COLUMN).unwrap();
    db.execute_batch(FIRST_ADMIN).unwrap();
    let mut q = db
        .prepare("SELECT id FROM users WHERE role = 'admin'")
        .unwrap();
    let admins: Vec<String> = q
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(admins, ["person-a"]);

    // On a platform with no one yet it changes nothing; `users_bootstrap` makes the first admin.
    let empty = Connection::open_in_memory().unwrap();
    empty
        .execute_batch(
            "CREATE TABLE users (id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL)",
        )
        .unwrap();
    empty.execute_batch(ROLE_COLUMN).unwrap();
    empty.execute_batch(FIRST_ADMIN).unwrap();
}

/// Per-instance membership's migration (docs/plans/membership.md): every person who exists is
/// owner of every instance in the index, so nobody loses access on deploy; agents and site
/// visitors get nothing, and the home instance's old id (R1) is kept under its new one.
#[test]
fn console_membership_migration_grants_owner() {
    use pigeon_capabilities::membership::{MEMBERS_SEED, MEMBERS_TABLE};
    use rusqlite::Connection;

    let open = |index: Option<&str>| {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE users (id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);",
        )
        .unwrap();
        for (id, kind) in [
            ("person-a", "standard"),
            ("sam", "standard"),
            ("agent", "service"),
            ("visitor", "site:notes.example.org"),
        ] {
            db.execute(
                "INSERT INTO users (id, kind, name, created_at) VALUES (?1, ?2, ?1, 1)",
                rusqlite::params![id, kind],
            )
            .unwrap();
        }
        if let Some(index) = index {
            db.execute(
                "INSERT INTO settings (key, value, expires_at) VALUES ('instances:index', ?1, 9)",
                [index],
            )
            .unwrap();
        }
        db.execute_batch(MEMBERS_TABLE).unwrap();
        db.execute_batch(MEMBERS_SEED).unwrap();
        let mut q = db
            .prepare("SELECT instance, person_id, role FROM members ORDER BY instance, person_id")
            .unwrap();
        q.query_map([], |r| {
            Ok(format!(
                "{} {} {}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<String>>()
    };
    assert_eq!(
        open(Some(r#"["incumbent-a","pigeon.dev","sandbox","home-a"]"#)),
        [
            "home-a person-a owner",
            "home-a sam owner",
            "incumbent-a person-a owner",
            "incumbent-a sam owner",
            "pigeon.dev person-a owner",
            "pigeon.dev sam owner",
            "sandbox person-a owner",
            "sandbox sam owner",
        ]
    );
    // Before R1 has run, home's old id is kept under its new one, as every lookup keys it.
    assert_eq!(
        open(Some(r#"["pigeon-security/platform"]"#)),
        ["pigeon.dev person-a owner", "pigeon.dev sam owner"]
    );
    assert_eq!(
        pigeon_capabilities::membership::key("pigeon-security/platform"),
        "pigeon.dev"
    );
    // A platform with no instances yet gets no rows.
    assert!(open(None).is_empty());
}

/// Who may do what on an instance: a viewer reads but neither writes nor approves; an operator
/// writes and approves; an owner also manages members; a platform admin is owner everywhere.
/// Console writes and approvals ask `write_need`; every tool from outside asks `tool_need`
/// (a console read with its read arguments is a read, anything else a write). A platform-wide
/// request is about the home instance. Service users and apps act as the person they act for.
#[test]
fn console_membership_roles() {
    use pigeon_capabilities::console::ops::{app_read_instance, with_roles};
    use pigeon_capabilities::membership::{
        Access, LAST_OWNER, Need, Role, member_change, parse_setting, tool_need, write_need,
    };
    use pigeon_capabilities::users::{Caller, User, person_of};

    let instances = ["incumbent-a", "pigeon.dev", "sandbox", "home-a"];
    let access = |person: &str, admin: bool, roles: &[(&str, Role)]| Access {
        person: person.into(),
        admin,
        roles: roles.iter().map(|(i, r)| (i.to_string(), *r)).collect(),
        home: Some("pigeon.dev".into()),
        instances: instances.iter().map(|i| i.to_string()).collect(),
    };
    let viewer = access("sam", false, &[("incumbent-a", Role::Viewer)]);
    let operator = access(
        "kai",
        false,
        &[
            ("incumbent-a", Role::Operator),
            ("pigeon.dev", Role::Viewer),
        ],
    );
    let admin = access("person-a", true, &[]);

    // A viewer reads, and neither writes nor approves there; nothing at all elsewhere.
    assert_eq!(viewer.check(Some("incumbent-a"), Role::Viewer), Ok(()));
    let refused = viewer
        .check(Some("incumbent-a"), Role::Operator)
        .unwrap_err();
    assert!(
        refused.contains("operator or above on instance incumbent-a"),
        "{refused}"
    );
    assert!(refused.contains("a viewer"), "{refused}");
    let none = viewer.check(Some("sandbox"), Role::Viewer).unwrap_err();
    assert!(none.contains("not a member"), "{none}");
    // A platform-wide request (no instance, or one not made yet) is about home.
    assert!(viewer.check(None, Role::Viewer).is_err());
    assert!(viewer.check(Some("brand-new"), Role::Viewer).is_err());
    // An operator writes and approves there; reads home, writes nothing platform-wide.
    assert_eq!(operator.check(Some("incumbent-a"), Role::Operator), Ok(()));
    assert_eq!(operator.check(None, Role::Viewer), Ok(()));
    assert!(operator.check(None, Role::Operator).is_err());
    // An admin is owner everywhere, home and new instances included, with no rows.
    for i in [
        None,
        Some("sandbox"),
        Some("brand-new"),
        Some("pigeon-security/platform"),
    ] {
        assert_eq!(admin.check(i, Role::Owner), Ok(()), "{i:?}");
    }
    assert_eq!(admin.role("home-a"), Some(Role::Owner));
    // Before R1, home's old id names its membership too.
    assert_eq!(
        operator.role("pigeon-security/platform"),
        Some(Role::Viewer)
    );

    // Members: an owner or an admin manages them; an operator does not.
    let owner = access("rowan", false, &[("sandbox", Role::Owner)]);
    assert_eq!(owner.may_manage("sandbox"), Ok(()));
    assert!(owner.may_manage("incumbent-a").is_err());
    assert!(operator.may_manage("incumbent-a").is_err());
    assert_eq!(admin.may_manage("incumbent-a"), Ok(()));
    assert!(
        admin
            .may_manage("nowhere")
            .unwrap_err()
            .contains("no instance")
    );
    assert_eq!(parse_setting("none"), Ok(None));
    assert_eq!(parse_setting(" operator "), Ok(Some(Role::Operator)));
    assert!(parse_setting("admin").is_err());

    // The last owner stays one, unless the platform has an admin.
    let one = ["rowan".to_string()];
    let two = ["rowan".to_string(), "kai".to_string()];
    assert_eq!(
        member_change(&one, 0, "rowan", None).unwrap_err(),
        LAST_OWNER
    );
    assert_eq!(
        member_change(&one, 0, "rowan", Some(Role::Operator)).unwrap_err(),
        LAST_OWNER
    );
    assert_eq!(member_change(&one, 0, "rowan", Some(Role::Owner)), Ok(()));
    assert_eq!(
        member_change(&one, 1, "rowan", None),
        Ok(()),
        "an admin exists"
    );
    assert_eq!(member_change(&two, 0, "rowan", Some(Role::Viewer)), Ok(()));
    assert_eq!(member_change(&one, 0, "sam", None), Ok(()), "not an owner");

    // Console writes: operator on the instance they target; a site's instance; home for a
    // platform-wide one; an approval's own instance; the `users` writes ask their own rules.
    let need = |id: &str, target: Value| write_need(action(id).unwrap(), &target);
    for id in [
        "instance-put",
        "site-deploy",
        "site-rollback",
        "linked-unlink",
    ] {
        assert_eq!(
            need(id, json!("incumbent-a")),
            Need::On(Some("incumbent-a".into()), Role::Operator),
            "{id}"
        );
    }
    let site = json!({ "instance": "incumbent-a", "site": "blog", "host": "incumbent-a.test" });
    for id in ["visitor-invite", "visitor-revoke"] {
        assert_eq!(
            need(id, site.clone()),
            Need::On(Some("incumbent-a".into()), Role::Operator)
        );
    }
    for id in [
        "secret-set",
        "token-issue",
        "land-approve",
        "model-defaults",
        "run-stop",
    ] {
        assert_eq!(need(id, json!("x")), Need::On(None, Role::Operator), "{id}");
    }
    for id in ["approval-approve", "approval-deny"] {
        assert_eq!(need(id, json!("a1")), Need::Approval);
    }
    for id in [
        "passkey-remove",
        "invite",
        "person-admin",
        "member-set",
        "app-disconnect",
        "app-group-disconnect",
        "user-remove",
    ] {
        assert_eq!(need(id, json!("x")), Need::Own, "{id}");
    }

    // Tools from outside: a read with its read arguments needs viewer; with more, or any other
    // tool, operator; people, passkeys, apps, approvals and the switcher ask their own rules.
    assert_eq!(
        tool_need(
            "sites",
            "site_releases",
            &json!({ "instance": "incumbent-a" })
        ),
        Some(Role::Viewer)
    );
    assert_eq!(
        tool_need(
            "sites",
            "site_deploy",
            &json!({ "instance": "incumbent-a" })
        ),
        Some(Role::Operator)
    );
    assert_eq!(
        tool_need("ai_agents", "ai_agents_config", &json!({})),
        Some(Role::Viewer)
    );
    assert_eq!(
        tool_need(
            "ai_agents",
            "ai_agents_config",
            &json!({ "max_live_runs": 2 })
        ),
        Some(Role::Operator),
        "a read that also sets is a write"
    );
    assert_eq!(
        tool_need("land", "land", &json!({ "branch": "claude/x" })),
        Some(Role::Operator)
    );
    for (cap, tool) in [
        ("users", "instance_member_set"),
        ("users", "users_whoami"),
        ("approvals", "approvals_list"),
        ("passkeys", "passkeys_remove"),
        ("dispatch", "call"),
        ("instances", "instances_list"),
        ("instances", "console_manifest"),
    ] {
        assert_eq!(tool_need(cap, tool, &json!({})), None, "{tool}");
    }
    // The console's own reads: viewer on their instance, or home; the whole inbox filters.
    assert_eq!(
        app_read_instance("app_site_hosts", &json!({ "instance": "incumbent-a" })),
        Some(Some("incumbent-a"))
    );
    assert_eq!(app_read_instance("app_people", &json!({})), Some(None));
    assert_eq!(app_read_instance("app_inbox", &json!({})), None);
    assert_eq!(
        app_read_instance("app_inbox", &json!({ "instance": "sandbox" })),
        Some(Some("sandbox"))
    );
    assert_eq!(
        app_read_instance("site_releases", &json!({ "instance": "x" })),
        None
    );

    // The switcher shows only the person's instances; an admin sees all.
    assert_eq!(viewer.visible(instances), ["incumbent-a"]);
    assert_eq!(operator.visible(instances), ["incumbent-a", "pigeon.dev"]);
    assert_eq!(admin.visible(instances), instances);
    // Access › People: each person's roles on the instances the one asking may see.
    let people = vec![
        json!({ "id": "person-a", "admin": true }),
        json!({ "id": "kai", "admin": false }),
        json!({ "id": "sam", "admin": false }),
    ];
    let rows = [
        json!({ "instance": "incumbent-a", "person_id": "kai", "role": "operator" }),
        json!({ "instance": "pigeon.dev", "person_id": "kai", "role": "viewer" }),
        json!({ "instance": "incumbent-a", "person_id": "sam", "role": "viewer" }),
        json!({ "instance": "sandbox", "person_id": "sam", "role": "owner" }),
    ];
    let (seen, people) = with_roles(&viewer, people, &rows);
    assert_eq!(seen, ["incumbent-a"]);
    assert_eq!(
        people[0]["roles"],
        json!({ "incumbent-a": "owner" }),
        "an admin"
    );
    assert_eq!(people[1]["roles"], json!({ "incumbent-a": "operator" }));
    assert_eq!(
        people[2]["roles"],
        json!({ "incumbent-a": "viewer" }),
        "sandbox is not shown to a viewer of incumbent-a only"
    );

    // member-set: the console's only, bound to the instance, the person and the role.
    let a = action("member-set").unwrap();
    assert!(!a.by_bearer);
    assert_eq!(a.handler, Handler::Capability("users"));
    assert_eq!(
        a.change(&json!({ "person": "u_sam", "role": "viewer" }), Step::Begin),
        Ok(json!({ "person": "u_sam", "role": "viewer" }))
    );
    assert!(
        a.change(&json!({ "person": "u_sam", "role": "admin" }), Step::Begin)
            .is_err()
    );
    assert!(a.change(&json!({ "role": "viewer" }), Step::Begin).is_err());
    assert_ne!(
        bound_purpose(
            "member-set",
            "person-a",
            json!("incumbent-a"),
            json!({ "person": "u_sam", "role": "viewer" }),
            Step::Begin
        ),
        bound_purpose(
            "member-set",
            "person-a",
            json!("incumbent-a"),
            json!({ "person": "u_sam", "role": "owner" }),
            Step::Begin
        ),
    );

    // An agent's instance_member_set, waiting for the person's passkey, in plain words.
    use pigeon_capabilities::approvals::plain_call;
    assert_eq!(
        plain_call(
            "instance_member_set",
            &json!({ "instance": "sandbox", "person": "u_sam", "role": "operator" }),
            &Value::Null
        ),
        "Make u_sam operator on instance sandbox"
    );
    assert_eq!(
        plain_call(
            "instance_member_set",
            &json!({ "instance": "sandbox", "person": "u_sam", "role": "none" }),
            &Value::Null
        ),
        "Remove u_sam from instance sandbox"
    );

    // Acting for a person: an app or agent is checked as the person it acts for, by bearer or
    // MCP alike; one acting for no one is not a person, so membership does not ask about it
    // (the platform's own automation, as before).
    let user = |id: &str, kind: &str| User {
        id: id.into(),
        kind: kind.into(),
        name: id.into(),
        created_at: 0,
    };
    let app = Caller {
        user: user("ios", "service"),
        acting_for: Some(user("sam", "standard")),
        run: None,
    };
    let person = person_of(&app).unwrap();
    assert_eq!(person.id, viewer.person);
    assert!(viewer.check(Some("incumbent-a"), Role::Operator).is_err());
    let agent = Caller {
        user: user("agent", "service"),
        acting_for: Some(user("kai", "standard")),
        run: Some("r1".into()),
    };
    assert_eq!(person_of(&agent).unwrap().id, operator.person);
    let loose = Caller {
        user: user("lander", "service"),
        acting_for: None,
        run: None,
    };
    assert!(person_of(&loose).is_none());
}

#[test]
fn console_write_binds_the_exact_change_caller_and_action() {
    let release = format!("release-{}", "a".repeat(43));
    let other = format!("release-{}", "b".repeat(43));
    let p = |caller: &str, target: &str, rel: &str| {
        bound_purpose(
            "site-rollback",
            caller,
            json!(target),
            json!({ "release": rel }),
            Step::Finish,
        )
        .unwrap()
    };
    let begun = bound_purpose(
        "site-rollback",
        "u1",
        json!(" blog "),
        json!({ "release": release }),
        Step::Begin,
    )
    .unwrap();
    assert_eq!(
        begun,
        p("u1", "blog", &release),
        "finish with the same body"
    );
    assert_ne!(
        begun,
        p("u1", "blog", &other),
        "a changed change is refused"
    );
    assert_ne!(
        begun,
        p("u1", "docs", &release),
        "a changed target is refused"
    );
    assert_ne!(
        begun,
        p("u2", "blog", &release),
        "another caller is refused"
    );
    // Another action with the same target and change does not share it.
    let stop = bound_purpose("run-stop", "u1", json!("r1"), json!({}), Step::Begin).unwrap();
    let note = bound_purpose(
        "run-note",
        "u1",
        json!("r1"),
        json!({ "text": "hi" }),
        Step::Begin,
    )
    .unwrap();
    assert_ne!(stop, note);

    // A secret's value is bound by its digest and sent once, at finish; never in the purpose.
    let value = "ghp_new";
    let by_digest = bound_purpose(
        "secret-set",
        "u1",
        json!("GITHUB_MIRROR_TOKEN"),
        json!({ "digest": hash(value) }),
        Step::Begin,
    )
    .unwrap();
    let by_value = bound_purpose(
        "secret-set",
        "u1",
        json!("GITHUB_MIRROR_TOKEN"),
        json!({ "value": format!(" {value} ") }),
        Step::Finish,
    )
    .unwrap();
    assert_eq!(by_digest, by_value);
    assert!(!by_value.contains(value));
    let other_value = bound_purpose(
        "secret-set",
        "u1",
        json!("GITHUB_MIRROR_TOKEN"),
        json!({ "value": "ghp_other" }),
        Step::Finish,
    )
    .unwrap();
    assert_ne!(by_digest, other_value);
    assert!(
        bound_purpose(
            "secret-set",
            "u1",
            json!("X"),
            json!({ "digest": hash(value) }),
            Step::Finish
        )
        .is_err(),
        "finish needs the value"
    );

    // An instance record is bound by its digest; an edited one is another change.
    let record = r#"{"id":"blog","version":3}"#;
    let a = bound_purpose(
        "instance-put",
        "u1",
        json!("blog"),
        json!({ "record": record, "digest": hash(record) }),
        Step::Begin,
    )
    .unwrap();
    assert_eq!(
        a,
        bound_purpose(
            "instance-put",
            "u1",
            json!("blog"),
            json!({ "record": record }),
            Step::Finish
        )
        .unwrap()
    );
    assert_ne!(
        a,
        bound_purpose(
            "instance-put",
            "u1",
            json!("blog"),
            json!({ "record": r#"{"id":"blog","version":4}"# }),
            Step::Finish
        )
        .unwrap()
    );
    assert!(
        bound_purpose(
            "instance-put",
            "u1",
            json!("blog"),
            json!({ "record": record, "digest": "x" }),
            Step::Begin
        )
        .is_err()
    );

    let audit_purpose = |intent, step| {
        bound_purpose(
            "instance-put",
            "u1",
            json!("blog"),
            json!({ "record": record, "jobs_audit": intent }),
            step,
        )
    };
    let create = audit_purpose("create", Step::Begin).unwrap();
    assert_eq!(create, audit_purpose("create", Step::Finish).unwrap());
    assert_ne!(create, audit_purpose("reuse", Step::Finish).unwrap());
    assert_ne!(create, a);
    assert!(audit_purpose("automatic", Step::Begin).is_err());

    // Approving binds the approval's own digest too: a different call under the same id differs.
    let ap = action("approval-approve").unwrap();
    let t = json!("a1");
    assert_ne!(
        digest(ap, "u1", &t, &json!({}), Some("console:approval:a1:d1")),
        digest(ap, "u1", &t, &json!({}), Some("console:approval:a1:d2"))
    );
}

#[test]
fn console_write_checks_targets_and_changes() {
    let check = |id: &str, target: Value, change: Value| {
        let a = action(id).unwrap();
        a.target(&target)
            .and_then(|_| a.change(&change, Step::Begin))
    };
    assert!(check("run-stop", json!("r1"), json!({})).is_ok());
    assert!(
        check("run-stop", json!("r1"), json!({ "all": true })).is_err(),
        "no other field"
    );
    assert!(check("run-stop", json!("r/1"), json!({})).is_err());
    assert!(check("site-rollback", json!("blog"), json!({ "release": "main" })).is_err());
    assert!(
        check("site-deploy", json!("blog"), json!({})).is_ok(),
        "main by default"
    );
    assert!(check("site-deploy", json!("blog"), json!({ "rev": "a b" })).is_err());
    assert!(
        check(
            "model-defaults",
            Value::Null,
            json!({ "set": { "executor": "cf-openai" } })
        )
        .is_ok()
    );
    assert!(
        check(
            "model-defaults",
            json!("models"),
            json!({ "set": { "root": "x" } })
        )
        .is_err()
    );
    assert!(
        check(
            "model-defaults",
            json!("other"),
            json!({ "set": { "executor": "x" } })
        )
        .is_err()
    );
    assert!(check("model-defaults", Value::Null, json!({ "set": {} })).is_err());
    assert!(check("agents-config", Value::Null, json!({ "max_live_runs": 8 })).is_ok());
    assert!(check("agents-config", Value::Null, json!({ "max_live_runs": -1 })).is_err());
    assert!(
        check("agents-config", Value::Null, json!({})).is_err(),
        "it sets something"
    );
    assert!(check("token-issue", json!(" cloud env "), json!({})).is_ok());
    assert!(check("token-issue", json!("x"), json!({ "days": 91 })).is_err());
    assert!(check("token-revoke", json!("short"), json!({})).is_err());
    assert!(check("land-approval", json!("yes"), json!({})).is_err());
    assert!(check("invite", json!("a\nb"), json!({})).is_err());
    let site = json!({ "instance": "alpha", "site": "blog", "host": "blog.example.test" });
    assert!(check("visitor-invite", site.clone(), json!({ "name": "Alex" })).is_ok());
    assert!(
        check(
            "visitor-invite",
            json!({ "instance": "alpha" }),
            json!({ "name": "Alex" })
        )
        .is_err()
    );
    assert!(check("visitor-revoke", site, json!({ "user": "u/1" })).is_err());

    // A tool write's arguments: the target is its instance or run.
    let rel = format!("release-{}", "a".repeat(43));
    let a = action("site-rollback").unwrap();
    assert_eq!(
        a.args(&json!("blog"), &json!({ "release": rel })),
        json!({ "instance": "blog", "release": rel })
    );
    let a = action("run-note").unwrap();
    assert_eq!(
        a.args(&json!("r1"), &json!({ "text": "hi" })),
        json!({ "run": "r1", "text": "hi" })
    );

    // The summary says what changes, never a secret's value.
    let a = action("secret-set").unwrap();
    let s = a.summary(&json!("X"), &a.bound(&json!({ "value": "ghp_new" })));
    assert!(s.change.iter().all(|l| !l.contains("ghp_new")));
    assert!(!s.destructive && s.target == "X");
    let a = action("site-rollback").unwrap();
    let s = a.summary(&json!("blog"), &json!({ "release": rel }));
    assert!(s.destructive && s.change == [format!("release: {rel}")]);
}

#[test]
fn console_write_challenges_are_single_use_and_expire() {
    let kept = || {
        Some(Stored {
            purpose: "console:write:run-stop:d".into(),
            challenge: "c".into(),
            expires_ms: 1_000,
        })
    };
    let mut s = kept();
    assert_eq!(
        redeem(&mut s, "console:write:run-stop:d", 999),
        Ok("c".into())
    );
    assert!(
        redeem(&mut s, "console:write:run-stop:d", 999).is_err(),
        "used once"
    );
    assert!(
        redeem(&mut kept(), "console:write:run-stop:d", 1_000).is_err(),
        "expired"
    );
    let mut s = kept();
    assert!(
        redeem(&mut s, "console:write:run-stop:other", 1).is_err(),
        "another change"
    );
    assert!(s.is_none(), "and gone after a wrong answer");
    assert!(redeem(&mut None, "x", 0).is_err());
}

#[test]
fn console_ops_allow_the_reads_the_console_needs_and_nothing_else() {
    for op in [
        "app_inbox",
        "approvals_list",
        "land_list",
        "instances_list",
        "app_linked_details",
        "app_jobs_audit_plan",
        "capabilities_versions",
        "capabilities_upgrade_plan",
        "site_releases",
        "app_site_hosts",
        "app_site_visitors",
        "data_read_list_objects",
        "source_read_file",
        "ci_jobs",
        "observability_worker_metrics",
        "data_ingest_report",
        "ai_agents_status",
        "ai_agents_compare",
        "cost_daily",
        "secrets_list",
        "credentials_expiry",
        "app_proxy_tokens",
        "app_people",
        "tokens_status",
        "users_people",
        "oauth_clients",
        "architecture_describe",
        "ai_agents_models",
        "ai_agents_config",
    ] {
        assert!(read_keys(op).is_some(), "{op}");
        assert!(allowed(op, &json!({})), "{op}");
    }
    assert!(allowed(
        "site_releases",
        &json!({ "instance": "blog", "limit": 5 })
    ));
    assert!(allowed("app_inbox", &json!({ "instance": "blog" })));
    // Platform › Architecture reads the selected instance's own (capability scoping, M1).
    assert!(allowed(
        "architecture_describe",
        &json!({ "svg": true, "instance": "blog" })
    ));
    assert_eq!(read_keys("console_manifest"), Some(&["instance"][..]));
    // The instance areas' reads take the instance, and are bound to its record when they do.
    for (op, args) in [
        (
            "data_read_list_objects",
            json!({ "instance": "blog", "prefix": "img/", "delimiter": "/", "max_keys": 100, "token": "t" }),
        ),
        (
            "ci_jobs",
            json!({ "instance": "blog", "state": "failed", "limit": 50 }),
        ),
        ("ci_status", json!({ "instance": "blog", "id": "j1" })),
        (
            "observability_worker_metrics",
            json!({ "instance": "blog", "hours": 24 }),
        ),
        (
            "data_ingest_report",
            json!({ "instance": "blog", "run": "r1" }),
        ),
    ] {
        assert!(allowed(op, &args), "{op} {args}");
    }
    // Ingest › Runs' own read went with the view (console-timeline.md, phase 8).
    assert!(!allowed("app_ingest_runs", &json!({ "instance": "blog" })));
    for op in INSTANCE_OPS {
        assert!(
            read_keys(op).is_some_and(|keys| keys.contains(&"instance")),
            "{op}"
        );
    }
    // A bound storage read cannot also name a raw account or bucket.
    let record: pigeon_capabilities::instances::record::Instance = serde_json::from_value(json!({
        "id": "blog", "title": "Blog", "account": { "kind": "home" },
        "data": { "read": { "state": "enabled", "store": "scaleway:archive", "bucket": "blog-assets" } },
    }))
    .unwrap();
    let bind = |tool: &str, args: Value| {
        pigeon_capabilities::instances::tools::bind_global("blog", Some(&record), tool, &args)
    };
    assert_eq!(
        bind(
            "data_read_list_objects",
            json!({ "instance": "blog", "prefix": "img/" })
        ),
        Ok(json!({ "instance": "blog", "prefix": "img/" }))
    );
    assert!(
        bind(
            "data_read_list_objects",
            json!({ "instance": "blog", "bucket": "other" })
        )
        .is_err()
    );
    assert!(
        bind("ci_jobs", json!({ "instance": "blog" })).is_err(),
        "CI is off"
    );
    // site_releases is instance-targeted like deploy and rollback, so a global call is bound to
    // the approved record and signed with its instance context.
    assert!(
        pigeon_capabilities::instances::tools::global_target(
            "sites",
            "site_releases",
            &json!({ "instance": "blog" })
        )
        .unwrap()
        .is_some()
    );
    // Unlisted ops, and listed ones with arguments that would write, are refused.
    for (op, args) in [
        ("site_rollback", json!({ "instance": "blog" })),
        ("secrets_request", json!({})),
        ("data_ingest_status", json!({ "instance": "blog" })),
        ("ai_agents_models", json!({ "set": { "executor": "x" } })),
        ("ai_agents_config", json!({ "max_live_runs": 1 })),
        (
            "data_read_get_object",
            json!({ "account": "a", "bucket": "b", "key": "k", "presign": true }),
        ),
        ("cost_daily", json!({ "range": "7d", "extra": 1 })),
        ("cost_daily", json!([])),
        // A run's stop, note and extension are writes now (run-stop, run-note, run-extend).
        ("ai_agents_stop", json!({ "run": "r1" })),
        ("ai_agents_note", json!({ "run": "r1", "text": "hi" })),
        ("ai_agents_extend", json!({ "run": "r1", "turns": 5 })),
        ("app_people", json!({ "user_id": "u1" })),
    ] {
        assert!(!allowed(op, &args), "{op} {args}");
    }
    let mut names: Vec<&str> = READS.iter().map(|(n, _)| *n).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), READS.len(), "each read once");

    // The inbox for one instance: its calls, drafts and plans; landings only on the home one.
    let listing = json!({
        "calls": [{ "id": "c1", "args": { "instance": "blog" } }, { "id": "c2", "args": {} }],
        "drafts": [{ "id": "d1", "instance": "blog" }, { "id": "d2", "instance": "docs" }],
        "plans": [], "other": [{ "id": "o1", "summary": { "instance": "blog" } }],
        "landings": [{ "id": "l1" }],
    });
    let ids = |v: &Value, list: &str| -> Vec<String> {
        v[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect()
    };
    let blog = inbox_for(listing.clone(), "blog", false);
    assert_eq!(ids(&blog, "calls"), ["c1"]);
    assert_eq!(ids(&blog, "drafts"), ["d1"]);
    assert_eq!(ids(&blog, "other"), ["o1"]);
    assert!(ids(&blog, "landings").is_empty());
    assert_eq!(ids(&inbox_for(listing, "home", true), "landings"), ["l1"]);
    // Delegations (docs/plans/approval-delegation.md): the grants waiting for the passkey and
    // those in force, by instance like the rest; an answer without them is left without them.
    let listing = json!({
        "grants": [
            { "id": "g1", "instance": "blog", "summary": { "instance": "blog" } },
            { "id": "g2", "instance": "docs", "summary": { "instance": "docs" } },
        ],
        "delegations": [{ "id": "g0", "instance": "docs" }, { "id": "g3", "instance": "blog" }],
    });
    let blog = inbox_for(listing, "blog", false);
    assert_eq!(ids(&blog, "grants"), ["g1"]);
    assert_eq!(ids(&blog, "delegations"), ["g3"]);
    let bare = inbox_for(json!({ "calls": [] }), "blog", false);
    assert!(bare["grants"].is_null() && bare["delegations"].is_null());
}

// ---- P15: the new console shell's contract (`console/web/shell.js`, `views.js`) ----

/// Every hosted capability's console views, each with the capability that declares it, as
/// `console_manifest` collects them from the platform Worker: core's own, and the AI Agents and
/// model gateway Workers', which core reads from their manifests as `remote.rs` does.
pub(super) fn hosted_views() -> Vec<(
    &'static str,
    pigeon_capabilities::console::sections::Section,
)> {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::console::sections::{Section, area_named};
    use pigeon_contract::Service;

    let caps: Vec<Box<dyn Capability>> = vec![
        Box::new(pigeon_capabilities::architecture::Architecture),
        Box::new(pigeon_capabilities::users::Users { host: "h".into() }),
        Box::new(pigeon_capabilities::secrets::Secrets {
            host: "h".into(),
            parent: "p".into(),
        }),
        Box::new(pigeon_capabilities::proxy::Tokens {
            proxy_host: "p".into(),
            backup: None,
        }),
        Box::new(pigeon_capabilities::observability::Observability {
            map: pigeon_core::lanes::Map {
                docs: vec![],
                shared: vec![],
                checks: vec![],
                core_first: None,
                workers: vec![],
            },
        }),
    ];
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    let mut platform: Vec<(&'static str, Section)> = caps
        .iter()
        .flat_map(|c| c.sections().into_iter().map(|s| (c.name(), s)))
        .chain(
            pigeon_capabilities::instances::multi_instance_sections()
                .into_iter()
                .map(|s| ("multi-instance", s)),
        )
        .collect();
    // Models: the model gateway's capability, as its manifest carries it.
    let models = pigeon_models::Models {
        gateways: Vec::new(),
        providers: Vec::new(),
        staged: Vec::new(),
        secrets_page: "https://x/secrets".into(),
        host: "h".into(),
        proxy_host: "p".into(),
    };
    let remote = pigeon_ai_agents::service::Agents.manifest().capabilities;
    for cap in remote.into_iter().chain([models.capability()]) {
        let name = leak(&cap.name);
        for s in cap.sections.into_iter().filter(|s| s.view) {
            let area = area_named(&s.tab).unwrap().id;
            platform.push((
                name,
                Section {
                    area,
                    id: leak(&s.id),
                    title: leak(&s.title),
                    description: "",
                    order: s.order,
                },
            ));
        }
    }
    platform
}

#[test]
fn jobs_view_and_reads_are_opt_in_per_instance() {
    use pigeon_capabilities::digitalocean::health::{JOB, JOBS};
    use pigeon_capabilities::instances::{manifest::manifest, record::Instance, tools::Scope};

    let mut raw = json!({"id":"linked", "title":"Linked", "account":{"kind":"linked"}});
    let scope_of = |raw: &serde_json::Value| {
        let record = serde_json::from_value::<Instance>(raw.clone()).unwrap();
        let scope = Scope::new(&record).unwrap();
        (record, scope)
    };

    let (_, scope) = scope_of(&raw);
    assert!(scope.bind(JOBS, &json!({})).is_err());

    raw["capabilities"] = json!({"jobs": {}});
    let (record, scope) = scope_of(&raw);
    assert_eq!(
        scope.bind(JOBS, &json!({})).unwrap(),
        json!({"instance":"linked"})
    );
    assert_eq!(
        scope.bind(JOB, &json!({"id":"older"})).unwrap()["id"],
        "older"
    );
    assert!(
        scope
            .bind(JOB, &json!({"id":"older", "instance":"other"}))
            .is_err()
    );
    assert!(scope.bind(JOBS, &json!({"id":"older"})).is_err());

    // Jobs › Runs was retired by the console timeline (phase 8): the reads stay, no view.
    let value = manifest(&record, &scope, &[], &[], None);
    assert!(
        value["areas"]
            .as_array()
            .unwrap()
            .iter()
            .all(|area| area["id"] != "jobs")
    );
}

/// Every area and view `console_manifest` can send: its answer for a home instance with every
/// instance capability enabled, given every hosted capability's views ([`hosted_views`]).
fn console_every_view() -> std::collections::BTreeMap<String, Vec<String>> {
    use pigeon_capabilities::instances::{manifest::manifest, record::Instance, tools::Scope};

    let record: Instance = serde_json::from_value(json!({
        "id": "all", "title": "All", "account": { "kind": "home" },
        "zones": ["example.com"], "worker": "all-worker",
        "repo": { "kind": "artifacts", "namespace": "example", "repo": "all" },
        "sites": [{ "name": "blog", "bucket": "all-site", "auth": "passkey", "targets": [] }],
        "publishing": { "state": "enabled", "site": "blog" },
        "storage": { "state": "enabled", "store": "s", "bucket": "b", "prefix": "p/" },
        "source": { "state": "enabled" },
        "ci": { "state": "enabled", "jobs": ["test"] },
        "observability": { "state": "enabled" },
        "capabilities": { "jobs": {}, "data": { "tier": "lite" }, "data-ingest": {}, "email": { "addresses": [{ "local": "a" }] } }
    }))
    .unwrap();
    let platform = hosted_views();
    let scope = Scope::new(&record).unwrap();
    let m = manifest(&record, &scope, &platform, &[], Some(0));
    m["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let views = a["views"].as_array().unwrap();
            (
                a["id"].as_str().unwrap().to_string(),
                views
                    .iter()
                    .map(|v| v["id"].as_str().unwrap().to_string())
                    .collect(),
            )
        })
        .collect()
}

#[test]
fn data_ingest_named_buckets_keep_scopes_and_credentials_separate() {
    use pigeon_capabilities::{console::write, ingest::connections, instances::record::Instance};

    let mut record: Instance = serde_json::from_value(json!({
        "id": "test", "title": "Test", "version": 4,
        "account": { "kind": "linked" },
        "data": { "ingest": { "connections": {
            "b2-backfill": {"provider":"backblaze","name":"b2-backfill","region":"us-west-004","bucket":"source-bucket"},
            "scw-backfill": {"provider":"scaleway","project":"12345678-1234-1234-1234-123456789abc","region":"fr-par","bucket":"source-bucket"},
            "spaces-backfill": {"provider":"digitalocean","region":"tor1","bucket":"source-bucket","prefix":"canary/"}
        }}}
    })).unwrap();
    for name in ["b2-backfill", "scw-backfill", "spaces-backfill"] {
        assert!(connections::binding(&record, name).is_ok());
    }
    assert!(connections::binding(&record, "other").is_err());
    assert_eq!(
        serde_json::to_value(&record).unwrap()["data"]["ingest"]["connections"]["spaces-backfill"]
            ["provider"],
        "digitalocean"
    );
    record.capabilities.remove("data");
    assert!(connections::binding(&record, "b2-backfill").is_err());

    let action = write::ACTIONS
        .iter()
        .find(|action| action.id == connections::SET_KEY)
        .unwrap();
    let target = json!({"instance":"test","name":"b2-backfill","version":4,"generation":null});
    assert_eq!(action.target(&target).unwrap(), target);
    assert!(
        action
            .target(&json!({"instance":"test","name":"../unsafe","version":4}))
            .is_err()
    );
    assert!(
        action
            .target(
                &json!({"instance":"test","name":"b2-backfill","version":4,"generation":"wrong"})
            )
            .is_err()
    );
}

#[test]
fn data_ingest_bucket_key_scope_covers_access_only_and_migrates_v1_keys() {
    use pigeon_capabilities::{
        ingest::connections::{self, Sealed},
        instances::record::Instance,
    };

    let runtime = |digest: char, revision: char| {
        json!({
            "image": format!(
                "registry.cloudflare.com/{}/pigeon-ingest-runner@sha256:{}",
                "a".repeat(32),
                digest.to_string().repeat(64)
            ),
            "revision": revision.to_string().repeat(40),
        })
    };
    let base = json!({
        "id": "test", "title": "Test", "version": 4,
        "account": { "kind": "linked", "account_id": "a".repeat(32) },
        "data": { "ingest": { "connections": {
            "b2": {"provider":"backblaze","name":"b2","region":"us-west-004",
                "bucket":"source-bucket","prefix":"txt/","runtime": runtime('b', '4')},
            "scw": {"provider":"scaleway","project":"12345678-1234-1234-1234-123456789abc",
                "region":"fr-par","bucket":"source-bucket","prefix":"txt/"}
        }}}
    });
    let with = |edit: &dyn Fn(&mut Value)| -> Instance {
        let mut value = base.clone();
        edit(&mut value);
        serde_json::from_value(value).unwrap()
    };
    // The retired v1 fingerprint: the whole binding, runtime included.
    let v1 = |record: &Instance, name: &str| {
        hash(
            &serde_json::to_string(&(
                "data-ingest-bucket-v1",
                &record.id,
                &record.account,
                name,
                connections::binding(record, name).unwrap(),
                None::<&str>,
            ))
            .unwrap(),
        )
    };
    let b2 = |edit: &'static str, value: Value| {
        with(&move |record: &mut Value| {
            record["data"]["ingest"]["connections"]["b2"][edit] = value.clone()
        })
    };
    let record = with(&|_| {});
    let scope = connections::scope(&record, "b2").unwrap();
    assert_ne!(scope, connections::scope(&record, "scw").unwrap());

    // Re-pinning or removing the runner image, or renaming the provenance label, keeps the key.
    let repinned = b2("runtime", runtime('f', '9'));
    let unpinned = with(&|r| {
        r["data"]["ingest"]["connections"]["b2"]
            .as_object_mut()
            .unwrap()
            .remove("runtime");
    });
    for same in [&repinned, &unpinned, &b2("name", json!("renamed"))] {
        assert_eq!(connections::scope(same, "b2").unwrap(), scope);
        assert_eq!(
            connections::sealed(same, "b2", &scope).unwrap(),
            Sealed::Current
        );
    }

    // Anything that changes what the key may reach invalidates it.
    let moved = [
        b2("bucket", json!("other-bucket")),
        b2("prefix", json!("txt/private/")),
        b2("prefix", json!("")),
        b2("region", json!("eu-central-003")),
        with(&|r| r["account"]["account_id"] = json!("c".repeat(32))),
        with(&|r| r["id"] = json!("other")),
        with(&|r| {
            let scaleway = r["data"]["ingest"]["connections"]["scw"].clone();
            r["data"]["ingest"]["connections"]["b2"] = scaleway;
        }),
    ];
    for other in &moved {
        assert_ne!(connections::scope(other, "b2").unwrap(), scope);
        assert_eq!(
            connections::sealed(other, "b2", &scope).unwrap(),
            Sealed::Changed
        );
        // A v1 key sealed for a different access scope is never migrated.
        assert_eq!(
            connections::sealed(&record, "b2", &v1(other, "b2")).unwrap(),
            Sealed::Changed
        );
    }
    let other_project = with(&|r| {
        r["data"]["ingest"]["connections"]["scw"]["project"] =
            json!("87654321-1234-1234-1234-123456789abc")
    });
    assert_ne!(
        connections::scope(&other_project, "scw").unwrap(),
        connections::scope(&record, "scw").unwrap()
    );

    // A v1 key saved under the current runtime (or before any runtime pin) migrates.
    assert_eq!(
        connections::sealed(&record, "b2", &v1(&record, "b2")).unwrap(),
        Sealed::Legacy
    );
    assert_eq!(
        connections::sealed(&record, "b2", &v1(&unpinned, "b2")).unwrap(),
        Sealed::Legacy
    );
    assert_eq!(
        connections::sealed(&unpinned, "b2", &v1(&unpinned, "b2")).unwrap(),
        Sealed::Legacy
    );
    assert_eq!(
        connections::sealed(&record, "scw", &v1(&record, "scw")).unwrap(),
        Sealed::Legacy
    );
    // A v1 key saved under some other runtime cannot be recognised, nor a v1 key of another
    // connection name.
    assert_eq!(
        connections::sealed(&record, "b2", &v1(&repinned, "b2")).unwrap(),
        Sealed::Changed
    );
    assert_eq!(
        connections::sealed(&record, "scw", &v1(&record, "b2")).unwrap(),
        Sealed::Changed
    );
    // Once migrated, the v2 scope survives the re-pin that would have broken a v1 key.
    assert_eq!(
        connections::sealed(&repinned, "b2", &scope).unwrap(),
        Sealed::Current
    );
}

#[test]
fn data_ingest_scope_requires_data_and_uses_the_approved_spaces_prefix() {
    use pigeon_capabilities::{catalogue, ingest, instances::tools::Scope};

    let mut record: pigeon_capabilities::instances::record::Instance =
        serde_json::from_value(json!({
            "id": "pigeon.dev",
            "title": "pigeon",
            "account": { "kind": "home" },
            "capabilities": { "data-ingest": {} }
        }))
        .unwrap();
    assert!(
        catalogue::problems(&record)
            .iter()
            .any(|problem| problem.contains("needs \"data\""))
    );
    assert!(
        Scope::new(&record)
            .unwrap()
            .bind("data_ingest_plan", &json!({}))
            .is_err()
    );

    record
        .capabilities
        .insert("data".into(), Default::default());
    assert!(catalogue::problems(&record).is_empty());
    let scope = Scope::new(&record).unwrap();
    assert!(scope.capabilities().contains(&ingest::NAME));
    let args = json!({ "prefix": "approved/canary/" });
    assert!(scope.bind("data_ingest_plan", &args).is_ok());
    assert!(
        scope
            .bind("data_ingest_plan", &json!({"bucket": "other"}))
            .is_err()
    );
    assert!(
        scope
            .bind("data_ingest_start", &json!({"plan": "approval"}))
            .is_ok()
    );
    for tool in [
        "data_ingest_status",
        "data_ingest_report",
        "data_ingest_stop",
    ] {
        assert!(scope.bind(tool, &json!({"run": "legacy"})).is_ok());
    }
    assert_eq!(
        ingest::spaces_prefix("approved/", &json!({})).unwrap(),
        "approved/"
    );
    assert_eq!(
        ingest::spaces_prefix("approved/", &args).unwrap(),
        "approved/canary/"
    );
    assert!(ingest::spaces_prefix("approved/", &json!({"prefix": "approved-other/"})).is_err());
    assert!(ingest::spaces_prefix("approved/", &json!({"prefix": "approved/\n"})).is_err());
}

/// The double-quoted string literals in `src`, each with the text that follows it.
fn js_literals(src: &str) -> Vec<(String, &str)> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(start) = rest.find('"') {
        let body = &rest[start + 1..];
        let mut end = None;
        let mut escaped = false;
        for (i, c) in body.char_indices() {
            match c {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => {
                    end = Some(i);
                    break;
                }
                '\n' => break,
                _ => escaped = false,
            }
        }
        let Some(end) = end else {
            rest = body;
            continue;
        };
        out.push((body[..end].to_string(), &body[end + 1..]));
        rest = &body[end + 1..];
    }
    out
}

/// The literal arguments of every call of `func` in `src` (not a method of another name): the
/// first, and the second when it is a literal (`None` for `null` or anything else).
fn js_calls(src: &str, func: &str) -> Vec<(String, Option<String>)> {
    let pat = format!("{func}(");
    let mut out = Vec::new();
    for (at, _) in src.match_indices(&pat) {
        if src[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let args = src[at + pat.len()..].trim_start();
        if !args.starts_with('"') {
            continue;
        }
        let lits = js_literals(args);
        let (first, after) = &lits[0];
        let after = after.trim_start();
        let second = after
            .strip_prefix(',')
            .map(str::trim_start)
            .filter(|a| a.starts_with('"'))
            .map(|_| lits[1].0.clone());
        out.push((first.clone(), second));
    }
    out
}

/// The literals in the array `decl` declares in `src`: `const NAME = Object.freeze([...])`.
fn js_array(src: &str, decl: &str) -> Vec<String> {
    let at = src
        .find(decl)
        .unwrap_or_else(|| panic!("{decl} not in shell.js"));
    let rest = &src[at..];
    let open = rest.find('[').unwrap();
    let close = rest.find(']').unwrap();
    js_literals(&rest[open..close])
        .into_iter()
        .map(|(s, _)| s)
        .collect()
}

/// The reads of capability options (docs/plans/capability-options.md).
const OPTIONS_READS: &[&str] = &["capability_options", "capabilities_options"];

/// The recorded capability options: every capability the recorded list answers has its recorded
/// drawer, of the same instance; and every drawer's `reads` and `writes` are real names (in
/// `/app/op`'s READS and `write::ACTIONS`), covering every read and write inside it.
#[test]
fn console_options_fixtures() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web/fixtures");
    let read = |file: &str| -> Value {
        let body = std::fs::read_to_string(format!("{dir}/{file}"))
            .unwrap_or_else(|e| panic!("{file}: {e}"));
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{file}: {e}"))
    };
    let list = read("capabilities_options.json");
    let rows = list["capabilities"].as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        let name = row["name"].as_str().unwrap();
        let drawer = read(&format!("capability_options.{name}.json"));
        assert_eq!(drawer["capability"], name, "{name}");
        assert_eq!(drawer["instance"], list["instance"], "{name}");
        assert_eq!(drawer["declared"], row["declared"], "{name}: declared");
        assert_eq!(drawer["on"], row["on"], "{name}: on");
    }

    // Every Read ({op, args}) and Write ({action, target, change}) in an answer.
    fn walk<'a>(v: &'a Value, ops: &mut Vec<&'a Value>, acts: &mut Vec<&'a str>) {
        match v {
            Value::Object(m) => {
                if let (Some(Value::String(_)), Some(Value::Object(_))) =
                    (m.get("op"), m.get("args"))
                {
                    ops.push(v);
                }
                if let (Some(Value::String(a)), true) = (m.get("action"), m.contains_key("target"))
                {
                    acts.push(a);
                }
                for x in m.values() {
                    walk(x, ops, acts);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, ops, acts)),
            _ => {}
        }
    }
    let mut seen = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if !(file.starts_with("capability_options.") && file.ends_with(".json")) {
            continue;
        }
        seen += 1;
        let drawer = read(&file);
        let names = |key: &str| -> Vec<String> {
            drawer[key]
                .as_array()
                .unwrap_or_else(|| panic!("{file}: {key}"))
                .iter()
                .map(|n| n.as_str().unwrap().to_string())
                .collect()
        };
        let (reads, writes) = (names("reads"), names("writes"));
        assert!(reads.iter().any(|r| r == "capability_options"), "{file}");
        for name in &reads {
            if OPTIONS_READS.contains(&name.as_str()) {
                continue;
            }
            assert!(read_keys(name).is_some(), "{file}: {name} is not in READS");
        }
        for name in &writes {
            assert!(
                action(name).is_some(),
                "{file}: {name} is not a write action"
            );
        }
        let (mut ops, mut acts) = (Vec::new(), Vec::new());
        walk(&drawer, &mut ops, &mut acts);
        for read in ops {
            let op = read["op"].as_str().unwrap();
            assert!(
                reads.iter().any(|r| r == op),
                "{file}: {op} is not in its reads"
            );
            let keys = read_keys(op).unwrap_or(&[]);
            for key in read["args"].as_object().unwrap().keys() {
                assert!(keys.contains(&key.as_str()), "{file}: {op} takes no {key}");
            }
        }
        for name in acts {
            assert!(
                writes.iter().any(|w| w == name),
                "{file}: {name} is not in its writes"
            );
        }
        if !drawer["read_only"].as_bool().unwrap() {
            assert_eq!(drawer["save"]["action"], "instance-put", "{file}: save");
        }
    }
    assert!(seen >= rows.len());
}

/// P15, the console contract: every area and view `console_manifest` can send has a renderer in
/// the shell, and the shell registers
/// none it cannot send; every op the shell reads is in `/app/op`'s `READS`; every write it makes
/// is an action of the one write path; the shell's one stylesheet keeps colours in tokens and no
/// script sets an inline style or HTML; and fixture mode is never served.
#[test]
fn console_shell_contract() {
    use pigeon_capabilities::console::sections::{AREAS, area_named};
    use pigeon_capabilities::console::{Get, page};
    use std::collections::BTreeSet;

    let scripts: Vec<(&str, &str)> = page::ASSETS
        .iter()
        .filter(|(path, ..)| path.ends_with(".js"))
        .map(|(path, _, body)| (*path, *body))
        .collect();
    let shell = scripts
        .iter()
        .find(|(path, _)| path.ends_with("/shell.js"))
        .unwrap()
        .1;
    let all: String = scripts.iter().map(|(_, body)| *body).collect();

    // What the manifest can send: every area, on a fully enabled home instance.
    let every = console_every_view();
    let ids: Vec<&str> = every.keys().map(String::as_str).collect();
    let mut stable: Vec<&str> = AREAS.iter().map(|a| a.id).collect();
    stable.sort_unstable();
    assert_eq!(
        ids, stable,
        "a fully enabled home instance shows every area"
    );

    // Renderers: register(area, view|null, render).
    let mut renderers = BTreeSet::new();
    for (area, view) in js_calls(&all, "register") {
        let key = format!("{area}/{}", view.as_deref().unwrap_or("*"));
        assert!(renderers.insert(key.clone()), "{key} has two renderers");
    }
    let rendered = |area: &str, view: Option<&str>| {
        view.is_some_and(|v| renderers.contains(&format!("{area}/{v}")))
            || renderers.contains(&format!("{area}/*"))
    };
    for (area, views) in &every {
        if views.is_empty() {
            assert!(rendered(area, None), "{area} has no renderer");
        }
        for view in views {
            assert!(rendered(area, Some(view)), "{area}/{view} has no renderer");
        }
    }
    for key in &renderers {
        let (area, view) = key.split_once('/').unwrap();
        let known = every
            .get(area)
            .is_some_and(|views| view == "*" || views.iter().any(|v| v == view));
        assert!(known, "{key} is registered but no manifest sends it");
    }

    // The recorded manifests: areas as AREAS declares them, Inbox first, home-only
    // capabilities' views only on home, and only views the manifest can send.
    use pigeon_capabilities::catalogue;
    let hosted: Vec<&str> = hosted_views().into_iter().map(|(c, _)| c).collect();
    let capabilities: Vec<&str> = hosted
        .iter()
        .copied()
        .chain(
            pigeon_capabilities::instances::tools::CAPABILITIES
                .iter()
                .map(|c| c.name),
        )
        .collect();
    for (name, body) in [
        (
            "home",
            include_str!(
                "../../src/capabilities/src/console/web/fixtures/console_manifest.home.json"
            ),
        ),
        (
            "docs",
            include_str!(
                "../../src/capabilities/src/console/web/fixtures/console_manifest.docs.json"
            ),
        ),
        (
            "notes",
            include_str!(
                "../../src/capabilities/src/console/web/fixtures/console_manifest.notes.json"
            ),
        ),
    ] {
        let m: Value = serde_json::from_str(body).unwrap();
        assert_eq!(m["instance"]["id"], name);
        assert!(m["inbox"]["count"].is_u64(), "{name}: inbox.count");
        let home = m["instance"]["home"].as_bool().unwrap();
        let areas = m["areas"].as_array().unwrap();
        assert_eq!(areas[0]["id"], "overview", "{name}: Overview comes first");
        for a in areas {
            let id = a["id"].as_str().unwrap();
            let declared = area_named(id).unwrap_or_else(|| panic!("{name}: no area {id}"));
            assert_eq!(
                a,
                &json!({ "id": id, "title": declared.title, "group": declared.group,
                "key": declared.key, "views": a["views"] }),
                "{name}: {id}"
            );
            for v in a["views"].as_array().unwrap() {
                let view = v["id"].as_str().unwrap();
                assert!(
                    every[id].iter().any(|w| w == view),
                    "{name}: {id}/{view} is not sent"
                );
                // Each view names the capability that declares it, and a home-only one shows
                // on home alone (docs/plans/capability-scoping.md).
                let cap = v["capability"].as_str().unwrap();
                assert!(
                    capabilities.contains(&cap),
                    "{name}: {id}/{view} names an unknown capability {cap}"
                );
                let home_only = catalogue::find(cap)
                    .is_none_or(|e| e.availability == catalogue::Availability::HomeOnly);
                assert!(
                    home || !home_only || !hosted.contains(&cap),
                    "{name}: {id}/{view} is home-only"
                );
                assert!(v["upgrade"].is_null() || v["upgrade"]["since"].is_string());
            }
        }
    }

    // Reads: what the shell declares covers every literal op call, and is in READS.
    let reads = js_array(shell, "const READS");
    for (name, _) in js_calls(&all, "op") {
        assert!(
            reads.contains(&name),
            "op {name} is not in the shell's READS"
        );
    }
    for name in &reads {
        // The two capability-options reads come with the server track's ops.rs
        // (docs/plans/capability-options.md); the shell names them first.
        if OPTIONS_READS.contains(&name.as_str()) && read_keys(name).is_none() {
            continue;
        }
        assert!(
            read_keys(name).is_some(),
            "{name} is read by the shell but not allowed by /app/op"
        );
    }

    // Capability options: the shell reads both answers, and allows a read or write outside its
    // static lists only when the open drawer's answer (one op("capability_options") returned)
    // lists it. views/options.js names no capability, op or action: all arrive resolved.
    for name in OPTIONS_READS {
        assert!(reads.iter().any(|r| r == name), "the shell reads {name}");
    }
    assert_eq!(
        shell.matches("READS.includes(").count(),
        1,
        "one read check"
    );
    assert_eq!(
        shell.matches("WRITES.includes(").count(),
        1,
        "one write check"
    );
    assert!(
        shell.contains("const reads = (name) => READS.includes(name) || declared.reads.has(name);")
    );
    assert!(
        shell.contains(
            "const writes = (name) => WRITES.includes(name) || declared.writes.has(name);"
        )
    );
    assert!(shell.contains("if (!reads(name))"), "op checks reads()");
    assert_eq!(
        shell.matches("if (!writes(action))").count(),
        2,
        "confirm and write check writes()"
    );
    assert!(
        shell.contains("if (!served.has(answer))")
            && shell.contains("if (name === \"capability_options\" && data && typeof data === \"object\") served.add(data);"),
        "only a capability_options answer declares names"
    );
    let options = scripts
        .iter()
        .find(|(path, _)| path.ends_with("/views/options.js"))
        .expect("the shell loads views/options.js")
        .1;
    let named: BTreeSet<&str> = catalogue::CATALOGUE
        .iter()
        .map(|e| e.name)
        .chain(hosted.iter().copied())
        .chain(READS.iter().map(|(n, _)| *n))
        .chain(ACTIONS.iter().map(|a| a.id))
        .filter(|n| !OPTIONS_READS.contains(n))
        .collect();
    for (lit, _) in js_literals(options) {
        assert!(
            !named.contains(lit.as_str()),
            "views/options.js names {lit}: a drawer's names arrive in its answer"
        );
    }

    // Writes: every action the views name is declared, either one the write path sends
    // (WRITES: the one-click actions and card-approve) or one a card holds (CARD_WRITES), and is
    // an action of the write path (docs/plans/console-approvals-home.md).
    let writes = js_array(shell, "const WRITES");
    let card_writes = js_array(shell, "const CARD_WRITES");
    for at in all
        .match_indices("action: ")
        .map(|(at, _)| at + "action: ".len())
    {
        let segment = all[at..].split([',', '}', '\n']).next().unwrap();
        for (name, _) in js_literals(segment) {
            assert!(
                writes.contains(&name) || card_writes.contains(&name),
                "write {name} is in neither WRITES nor CARD_WRITES"
            );
        }
    }
    for name in writes.iter().chain(&card_writes) {
        assert!(
            action(name).is_some(),
            "{name} is not a /console/write action"
        );
    }
    for name in &writes {
        assert!(
            !card_writes.contains(name),
            "{name} is both one click and a card's"
        );
    }

    // P13: colours only in the stylesheet's tokens; no inline styles or HTML from scripts.
    let css = page::ASSETS
        .iter()
        .find(|(path, ..)| path.ends_with("/shell.css"))
        .unwrap()
        .2;
    let has_colour = |line: &str| {
        line.contains("rgb(")
            || line.contains("rgba(")
            || line.match_indices('#').any(|(at, _)| {
                let hex = line[at + 1..]
                    .chars()
                    .take_while(char::is_ascii_hexdigit)
                    .count();
                matches!(hex, 3 | 4 | 6 | 8)
                    && !line[at + 1 + hex..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
    };
    for line in css.lines() {
        assert!(
            !has_colour(line) || line.trim_start().starts_with("--"),
            "a literal colour outside the tokens: {line}"
        );
    }
    for (path, body) in &scripts {
        for line in body.lines() {
            assert!(!has_colour(line), "{path}: a literal colour: {line}");
        }
        for banned in [
            ".style",
            "style:",
            "\"style\"",
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
        ] {
            assert!(!body.contains(banned), "{path} uses {banned}");
        }
    }

    // Served at /app and every page below it; fixture mode never.
    for path in [
        "/app",
        "/app/",
        "/app/home/overview",
        "/app/docs/site/visitors",
    ] {
        assert_eq!(Get::route(path, None), Some(Get::App), "GET {path}");
    }
    for path in [
        "/app/fixtures.html",
        "/app/fixtures/console_manifest.json",
        "/app/views/nope.js",
        "/app/op",
    ] {
        assert_eq!(Get::route(path, None), None, "GET {path}");
    }
    let page = page::shell("Site <x>", Some("Ada"));
    assert!(!page.contains("data-fixtures"));
    assert!(page.contains("data-base=\"/app\"") && page.contains("data-person=\"Ada\""));
    assert!(page.contains("Site &lt;x&gt;") && !page.contains("<script>"));
    for (path, ..) in page::ASSETS {
        assert!(page.contains(path), "the page loads {path}");
        assert!(
            matches!(Get::route(path, None), Some(Get::Asset(..))),
            "GET {path}"
        );
    }

    // The sign-in mark: the apex pages' artwork, served from this origin (the policy allows no
    // other) at the path the stylesheet names relative to itself, and found by fixture mode
    // beside shell.css through a link to the same file.
    assert_eq!(page::MARK, format!("{}/mark/head.webp", page::BASE));
    assert!(
        css.contains("url(\"mark/head.webp\")"),
        "shell.css draws the mark"
    );
    assert_eq!(Get::route(page::MARK, None), Some(Get::Mark));
    assert!(!page::is_page(page::MARK));
    for near in ["/app/mark", "/app/mark/", "/app/mark/head.png"] {
        assert_ne!(Get::route(near, None), Some(Get::Mark), "GET {near}");
    }
    let fixture = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/console/web/mark/head.webp"
    ))
    .unwrap();
    assert_eq!(
        fixture,
        pigeon_core::home::Asset::MarkHead.bytes(),
        "fixture mode's mark is the served one"
    );
}

/// The timeline as home (docs/plans/console-timeline.md, phases 2 and 3): its routes are pages
/// the Worker serves, the shell parses them before any area and hands the settings sheet to a
/// `page("settings", …)` hook; the home reads only the ops it lists, each on `/app/op`; the
/// cost colours are tokens in light and dark; and fixture mode draws the home from recordings.
#[test]
fn console_timeline_home_routes_reads_and_tokens() {
    use pigeon_capabilities::console::{Get, page};

    // Routes: All spaces, a space's timeline (a dotted id spelled %2E, so it stays a page), its
    // settings sheet, and an area's page as before.
    assert_eq!(page::space_url(None), "/app");
    assert_eq!(page::space_url(Some("home")), "/app/home");
    assert_eq!(page::space_url(Some("pigeon.dev")), "/app/pigeon%2Edev");
    assert_eq!(
        page::space_url(Some("example-org/platform")),
        "/app/example-org%2Fplatform"
    );
    assert_eq!(
        page::settings_url("pigeon.dev", Some("access")),
        "/app/pigeon.dev/settings/access"
    );
    assert_eq!(page::settings_url("home", None), "/app/home/settings");
    for path in [
        page::space_url(None),
        page::space_url(Some("home")),
        page::space_url(Some("pigeon.dev")),
        page::settings_url("pigeon.dev", Some("access")),
        page::settings_url("home", None),
        page::url("home", "overview", None),
        page::url("pigeon.dev", "site", Some("visitors")),
    ] {
        assert_eq!(Get::route(&path, None), Some(Get::App), "GET {path}");
    }
    assert_eq!(
        page::page_instance(&page::space_url(Some("pigeon.dev"))),
        Some(("pigeon.dev".to_string(), ""))
    );
    for asset in ["/app/shell.css", "/app/shell.js", "/app/views.js"] {
        assert!(
            matches!(Get::route(asset, None), Some(Get::Asset(..))),
            "{asset}"
        );
    }

    let asset = |name: &str| {
        page::ASSETS
            .iter()
            .find(|(path, ..)| path.ends_with(name))
            .unwrap_or_else(|| panic!("the shell loads {name}"))
            .2
    };
    let shell = asset("/shell.js");
    // The settings tab is parsed before an area; "settings" is no area of the manifest's.
    assert!(shell.contains("if (area === SETTINGS) return { page: SETTINGS"));
    assert!(shell.contains("const SETTINGS = \"settings\";"));
    assert!(
        pigeon_capabilities::console::sections::area_named("settings").is_none(),
        "settings is a page, not an area"
    );
    assert!(shell.contains("const PAGES = new Set([\"timeline\", SETTINGS]);"));
    assert!(shell.contains("function page(name, render)"));
    assert!(shell.contains("    mailFrame, saveFile, allowDeclared, page, lib, svg,"));
    // Dots in a lone space segment, as page::space_url spells them.
    assert!(shell.contains("if (segs.length === 1) segs[0] = segs[0].replace(/\\./g, \"%2E\");"));
    let timeline = asset("/views/timeline.js");
    assert!(timeline.contains("shell.page(\"timeline\", timeline);"));
    // views.js lends the Inbox's lines to Needs you.
    let views = asset("/views.js");
    assert!(views.contains("shell.lib.inboxItems = inboxItems;"));
    assert!(views.contains("shell.lib.planLines = planLines;"));

    // The home's reads: exactly these, each in the shell's READS and on /app/op. A card's
    // record input reads the record it changes (instances_list).
    const HOME_READS: &[&str] = &[
        "timeline_list",
        "timeline_summary",
        "app_inbox",
        "instances_list",
    ];
    let reads = js_array(shell, "const READS");
    let used: std::collections::BTreeSet<String> = js_calls(timeline, "op")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(
        used,
        HOME_READS.iter().map(|s| s.to_string()).collect(),
        "the timeline reads only its own ops"
    );
    for name in HOME_READS
        .iter()
        .chain(&["app_site_footer", "instances_list"])
    {
        assert!(reads.iter().any(|r| r == name), "{name} is in READS");
        assert!(read_keys(name).is_some(), "{name} is on /app/op");
    }
    assert!(shell.contains("op(\"app_site_footer\", { instance: id })"));
    // The timeline's actions are writes of the one write path, named by its rows.
    for name in [
        "approval-approve",
        "approval-deny",
        "run-stop",
        "land-cancel",
        "site-rollback",
        "data-ingest-plan",
    ] {
        assert!(
            timeline.contains(&format!("\"{name}\"")),
            "timeline: {name}"
        );
        assert!(action(name).is_some(), "{name} is a write");
    }
    assert!(timeline.contains("action: a.action, id: a.target"));

    // The three cost colours, light and dark (the stylesheet's three token blocks).
    let css = asset("/shell.css");
    let blocks: Vec<&str> = [
        ":root {",
        ":root:not([data-theme=\"light\"]) {",
        ":root[data-theme=\"dark\"] {",
    ]
    .iter()
    .map(|open| {
        let at = css.find(open).unwrap_or_else(|| panic!("{open}"));
        &css[at..at + css[at..].find('}').unwrap()]
    })
    .collect();
    for token in ["--cost-sites:", "--cost-data:", "--cost-platform:"] {
        let values: Vec<&str> = blocks
            .iter()
            .map(|b| {
                let at = b.find(token).unwrap_or_else(|| panic!("{token} in {b}"));
                b[at + token.len()..].split(';').next().unwrap().trim()
            })
            .collect();
        assert_ne!(values[0], values[1], "{token} differs in dark");
        assert_eq!(values[1], values[2], "{token}: both dark blocks agree");
        assert!(css.contains(&format!("var({})", token.trim_end_matches(':'))));
    }

    // Fixture mode draws the home from these recordings.
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web/fixtures");
    let footer: Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{dir}/app_site_footer.json")).unwrap(),
    )
    .unwrap();
    assert!(footer["text"].is_string());
    assert!(
        footer["link"]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://")
    );
    let list: Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{dir}/timeline_list.json")).unwrap(),
    )
    .unwrap();
    for row in list["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .chain(list["rows"].as_array().unwrap())
    {
        for a in row["actions"].as_array().unwrap() {
            let name = a["action"].as_str().unwrap();
            assert!(timeline.contains(&format!("\"{name}\"")), "{name}");
        }
    }
}

/// The first console is gone for good (docs/plans/console-redesign.md, decommission
/// checklist): none of its files comes back, no source names its routes, panels or tools, its
/// assets and APIs answer 404, and each old bookmark is either one redirect to a page of the
/// console at `/app/<instance>/<area>/<view>` or a 404.
#[test]
fn console_decommissioned() {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::console::page::{self, BOOKMARKS, Bookmark, OLD_TABS};
    use pigeon_capabilities::console::sections::area_named;
    use pigeon_capabilities::console::{Console, Get, Post};

    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    for gone in [
        "console/approvals.js",
        "console/instances.js",
        "console/keys.js",
        "console/users.js",
        "console/console.css",
        "console/snapshot.rs",
        "console/web/legacy-shell.js",
        "console/web/legacy-shell.css",
        "console/web/management.js",
        "console/web/management.css",
        "console/web/sessions.js",
        "console/web/sessions.css",
        "console/web/cost.js",
        "console/web/cost.css",
        "console/web/settings.js",
        "console/web/settings.css",
        "console/web/connections.js",
        "console/web/connections.css",
        "console/web/architecture.js",
        "console/web/architecture.css",
        "site_passkeys/visitor.js",
    ] {
        let path = root.join("src/capabilities/src").join(gone);
        assert!(!path.exists(), "{gone} is back");
    }
    assert!(!root.join("src/ai-agents/src/page.rs").exists());

    // No source names the first console's routes, panels, tools or shims.
    const NAMES: &[&str] = &[
        "/console/api/section",
        "/console/site-access",
        "/secrets/put",
        "/tokens/issue",
        "/tokens/revoke",
        "/linked/unlink",
        "/instance/put",
        "/apple/adopt",
        "/apple/identity",
        "/app/next",
        "pigeonConsole",
        "legacy-shell",
        "legacyLink",
        "instances_tabs",
        "section_data",
        "SectionRequest",
        "visitor.js",
        "CONSOLE_TODO_PORT",
        "tab=management",
    ];
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| {
                ["rs", "js", "css", "html", "json", "toml", "swift"]
                    .contains(&e.to_str().unwrap_or(""))
            }) {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files);
    walk(&root.join("ios"), &mut files);
    assert!(files.len() > 100, "the walk found the sources");
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for name in NAMES {
            assert!(!text.contains(name), "{} names {name}", file.display());
        }
    }

    // Its assets and APIs answer 404.
    for gone in [
        "/console/api/section/credentials",
        "/console/api/section/approvals",
        "/console/keys.js",
        "/console/users.js",
        "/console/approvals.js",
        "/console/instances.js",
        "/console/console.css",
        "/app/legacy-shell.js",
        "/app/legacy-shell.css",
        "/app/sessions.js",
        "/app/cost.css",
        "/app/settings.js",
        "/app/connections.js",
        "/app/architecture.js",
        "/app/management.js",
        "/app/visitor.js",
        "/app/next/shell.js",
        "/app/next/views.js",
    ] {
        assert_eq!(Get::route(gone, None), None, "GET {gone}");
    }
    for gone in [
        "/console/site-access/hosts",
        "/console/site-access/list",
        "/console/site-access/invite/begin",
        "/secrets/put/begin",
        "/tokens/issue/begin",
        "/tokens/revoke/finish",
        "/linked/unlink/begin",
        "/instance/put/finish",
        "/apple/adopt/begin",
        "/app",
    ] {
        assert_eq!(Post::route(gone), None, "POST {gone}");
    }
    assert!(
        pigeon_capabilities::secrets::Secrets {
            host: "h".into(),
            parent: "p".into(),
        }
        .routes()
        .is_empty()
    );
    assert!(
        pigeon_capabilities::proxy::Tokens {
            proxy_host: "p".into(),
            backup: None,
        }
        .routes()
        .is_empty()
    );

    // Each old bookmark: one redirect to a page of the console, at a view the manifest sends, or
    // to the timeline when the view it went to was retired.
    let every = console_every_view();
    let lands = |to: page::To| match to {
        page::To::Timeline => {
            for to in [page::space_url(None), page::space_url(Some("home"))] {
                assert_eq!(Get::route(&to, None), Some(Get::App), "{to}");
            }
        }
        page::To::Area(area, view) => {
            assert!(area_named(area).is_some(), "{area}");
            if let Some(v) = view {
                assert!(every[area].iter().any(|w| w == v), "{area}/{v}");
            }
            let to = page::url("home", area, view);
            assert!(to.starts_with("/app/home/") && !to.contains('?'), "{to}");
            // The page it lands on is the console's, not another bookmark.
            assert_eq!(Get::route(&to, None), Some(Get::App), "{to}");
        }
    };
    for (_, to) in BOOKMARKS {
        lands(*to);
    }
    for (.., to) in OLD_TABS {
        lands(*to);
    }
    let area = |path: &str, query: Option<&str>| match Get::route(path, query) {
        Some(Get::Bookmark(Bookmark::Area {
            instance,
            area,
            view,
        })) => Some((instance, area, view)),
        _ => None,
    };
    let timeline = |instance: Option<&str>| {
        Some(Get::Bookmark(Bookmark::Timeline {
            instance: instance.map(String::from),
        }))
    };
    assert_eq!(Get::route("/", None), Some(Get::Bookmark(Bookmark::Root)));
    for (path, to) in [
        ("/instances", ("instances", Some("list"))),
        ("/architecture", ("platform", Some("architecture"))),
        ("/access", ("access", None)),
        ("/settings/", ("access", None)),
        ("/secrets", ("access", Some("secrets"))),
        ("/tokens", ("access", Some("tokens"))),
    ] {
        assert_eq!(area(path, None), Some((None, to.0, to.1)), "{path}");
    }
    // Inbox and Cost were retired (docs/plans/console-timeline.md, phase 8): their bookmarks
    // open the All spaces timeline.
    for path in ["/approvals", "/cost", "/gateways", "/cost/"] {
        assert_eq!(Get::route(path, None), timeline(None), "{path}");
    }
    for (query, instance, to) in [
        (
            "tab=management&subtab=credentials",
            None,
            ("access", Some("secrets")),
        ),
        ("tab=management", None, ("access", Some("secrets"))),
        (
            "tab=management&subtab=delegation",
            None,
            ("access", Some("people")),
        ),
        (
            "tab=sessions&subtab=compare",
            None,
            ("sessions", Some("compare")),
        ),
        (
            "instance=docs&tab=settings&subtab=site",
            Some("docs"),
            ("site", Some("sites")),
        ),
        ("instance=docs&tab=home", Some("docs"), ("overview", None)),
        ("instance=docs", Some("docs"), ("overview", None)),
    ] {
        assert_eq!(
            area("/app", Some(query)),
            Some((instance.map(String::from), to.0, to.1)),
            "/app?{query}"
        );
    }
    for (query, instance) in [
        ("tab=approvals", None),
        ("tab=cost&subtab=today", None),
        ("tab=cost&subtab=bogus", None),
        ("tab=sessions&subtab=main", None),
        ("tab=sessions", None),
        ("instance=docs&tab=cost", Some("docs")),
        // An instance id that is not one is dropped, not carried into the Location.
        ("instance=a%0d%0aX:1&tab=cost", None),
    ] {
        assert_eq!(
            Get::route("/app", Some(query)),
            timeline(instance),
            "/app?{query}"
        );
    }
    // The console's own pages are no bookmark, with or without a query.
    assert_eq!(Get::route("/app", Some("fixtures=1")), Some(Get::App));
    assert_eq!(
        Get::route("/app/home/overview", Some("tab=cost")),
        Some(Get::App)
    );
    // The console answers exactly these paths: its own, and the bookmarks.
    let console = Console {
        host: "h".into(),
        passkeys: pigeon_capabilities::passkeys::Passkeys {
            host: "h".into(),
            site_name: "s".into(),
        },
    };
    assert_eq!(
        console.routes(),
        [
            "/console/",
            "/app",
            "/approvals",
            "/instances",
            "/architecture",
            "/access",
            "/settings",
            "/secrets",
            "/tokens",
            "/cost",
            "/gateways",
        ]
    );

    // ---- The views the timeline replaced (docs/plans/console-timeline.md, phase 8): Inbox,
    // Jobs (Ingest), CI › Jobs, Sessions › Live, Cost and Site › Deployments.
    use pigeon_capabilities::console::sections::{RETIRED, retired};

    // No area, and no view any capability declares, is one of them.
    for id in ["inbox", "jobs", "ingest", "ci", "cost"] {
        assert!(area_named(id).is_none(), "area `{id}` is back");
        assert!(retired(id, None) && retired(id, Some("x")), "{id}");
    }
    assert!(retired("sessions", Some("live")) && !retired("sessions", Some("compare")));
    assert!(retired("site", Some("deployments")) && !retired("site", Some("sites")));
    assert!(!retired("sessions", None) && !retired("site", None));
    for (area, views) in &every {
        assert!(!retired(area, None), "area `{area}` is back");
        for v in views {
            assert!(!retired(area, Some(v)), "{area}/{v} is back");
        }
    }
    assert_eq!(
        every["sessions"],
        ["compare"],
        "Sessions keeps Compare only"
    );
    assert_eq!(every["site"], ["sites", "visitors"]);
    // A Worker built before phase 8 still sends Sessions › Live: the manifest leaves it out.
    {
        use pigeon_capabilities::console::sections::Section;
        use pigeon_capabilities::instances::{manifest::manifest, record::Instance, tools::Scope};
        let record: Instance = serde_json::from_value(json!({
            "id": "home", "title": "Home", "account": { "kind": "home" },
            "capabilities": { "ai-agents": {} }
        }))
        .unwrap();
        let old = Section {
            area: "sessions",
            id: "live",
            title: "Live",
            description: "",
            order: 10,
        };
        let compare = Section {
            id: "compare",
            title: "Compare",
            order: 20,
            ..old.clone()
        };
        let m = manifest(
            &record,
            &Scope::new(&record).unwrap(),
            &[("ai-agents", old), ("ai-agents", compare)],
            &[],
            None,
        );
        let ids: Vec<&str> = m["areas"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|a| a["views"].as_array().unwrap())
            .filter_map(|v| v["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"compare") && !ids.contains(&"live"),
            "{ids:?}"
        );
    }

    // Their renderers, files and fixtures are gone; the shell routes their URLs to the timeline.
    let web = root.join("src/capabilities/src/console/web");
    let read = |p: &str| std::fs::read_to_string(web.join(p)).unwrap();
    let views: String = [
        "views.js",
        "views/data.js",
        "views/sessions.js",
        "views/site.js",
        "views/timeline.js",
        "views/settings.js",
        "views/capabilities.js",
        "views/access.js",
        "views/platform.js",
        "views/options.js",
    ]
    .iter()
    .map(|p| read(p))
    .collect();
    for gone in [
        r#"register("inbox""#,
        r#"register("jobs""#,
        r#"register("ingest""#,
        r#"register("ci""#,
        r#"register("cost""#,
        r#"register("sessions", "live""#,
        r#"register("site", "deployments""#,
        r#"area: "inbox""#,
        r#"view: "deployments""#,
    ] {
        assert!(!views.contains(gone), "{gone} is back");
    }
    for gone in [
        "fixtures/cost_daily.json",
        "fixtures/cost_daily.today.json",
        "fixtures/cost_daily.all.json",
        "fixtures/ai_agents_status.json",
        "fixtures/land_list.json",
        "fixtures/ci_status.json",
        "fixtures/jobs_get.json",
    ] {
        assert!(!web.join(gone).exists(), "{gone} is back");
    }
    for gone in [
        "InboxScreen.swift",
        "JobsScreen.swift",
        "CIScreen.swift",
        "CostScreen.swift",
    ] {
        assert!(
            !root.join("ios/Pigeon/Screens").join(gone).exists(),
            "{gone} is back"
        );
    }
    // The app's Sessions keeps Compare only; nothing names a deleted screen. The old
    // area tab shell and its More screen must not return.
    let ios = |p: &str| std::fs::read_to_string(root.join("ios/Pigeon").join(p)).unwrap();
    let sessions = ios("Screens/SessionsScreen.swift");
    assert!(sessions.contains("SessionsCompare(context: context)"));
    for gone in [
        "SessionsLive",
        "ai_agents_status",
        "land_list",
        "run-note",
        "run-extend",
    ] {
        assert!(!sessions.contains(gone), "SessionsScreen.swift: {gone}");
    }
    for name in ["MoreScreen", "ShellBar", "TabLayout", "EditTabsView"] {
        assert!(
            !root
                .join(format!("ios/Pigeon/Navigation/{name}.swift"))
                .exists(),
            "{name} is back"
        );
    }
    assert!(!ios("Screens/SiteScreen.swift").contains("SiteDeploymentsView"));
    for file in &files {
        if file.extension().is_some_and(|e| e == "swift") {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            for gone in [
                "InboxScreen",
                "JobsScreen",
                "CIScreen",
                "CostScreen",
                "InboxItem",
                "DiffLine.plan",
            ] {
                assert!(!text.contains(gone), "{} names {gone}", file.display());
            }
        }
    }
    // What cards replaced (docs/plans/console-approvals-home.md, phase 5): no view sets a
    // credential, saves a drawer or a group with the passkey, or stages an offer by itself.
    for gone in [
        "setCredential",
        "Save with passkey",
        "Review and approve",
        "Verify and save with passkey",
        "offer.toggle(",
        "/linked/begin\", { instance: inst.id })",
    ] {
        assert!(!views.contains(gone), "{gone} is back");
    }
    let shell = read("shell.js");
    for (area, view) in RETIRED {
        let entry = match view {
            Some(v) => format!(r#"["{area}", "{v}"]"#),
            None => format!(r#"["{area}", null]"#),
        };
        assert!(shell.contains(&entry), "shell.js RETIRED lacks {entry}");
    }
    // The shell no longer reads what only they read. The tools stay on /app/op's list, which
    // is also what a viewer may read (membership::tool_need) and what the timeline reads as
    // the person; only the console's own Ingest › Runs read is gone.
    for gone in [
        "cost_daily",
        "ai_agents_status",
        "land_list",
        "ci_status",
        "jobs_get",
        "app_ingest_runs",
    ] {
        assert!(
            !shell.contains(&format!("\"{gone}\"")),
            "shell.js reads {gone}"
        );
    }
    assert_eq!(read_keys("app_ingest_runs"), None);
    for kept in [
        "app_inbox",
        "ci_jobs",
        "ci_status",
        "jobs_list",
        "jobs_get",
        "land_list",
        "ai_agents_status",
        "cost_daily",
        "site_releases",
        "ai_agents_compare",
    ] {
        assert!(read_keys(kept).is_some(), "{kept}");
    }
    assert!(read_keys("land_list").unwrap().contains(&"since"));
    assert!(INSTANCE_OPS.contains(&"jobs_get"));

    // Each of their URLs is exactly one redirect, to the timeline of the space it names: a
    // console page, not another bookmark.
    for (path, to) in [
        ("/app/home/inbox", Some("home")),
        ("/app/home/inbox/", Some("home")),
        ("/app/docs/jobs", Some("docs")),
        ("/app/docs/jobs/runs", Some("docs")),
        ("/app/docs/ingest", Some("docs")),
        ("/app/docs/ingest/runs", Some("docs")),
        ("/app/docs/ci", Some("docs")),
        ("/app/docs/ci/jobs", Some("docs")),
        ("/app/home/sessions/live", Some("home")),
        ("/app/home/cost", Some("home")),
        ("/app/home/cost/7d", Some("home")),
        ("/app/home/cost/today", Some("home")),
        ("/app/home/cost/all", Some("home")),
        ("/app/docs/site/deployments", Some("docs")),
        ("/app/pigeon.dev/inbox", Some("pigeon.dev")),
        (
            "/app/pigeon-security%2Fplatform/cost",
            Some("pigeon-security/platform"),
        ),
        // An id that cannot be carried into a URL goes to All spaces.
        ("/app/a%0d%0aX:1/inbox", None),
    ] {
        assert_eq!(Get::route(path, None), timeline(to), "{path}");
        assert_eq!(Get::route(path, Some("tab=cost")), timeline(to), "{path}?…");
        let location = page::space_url(to);
        assert_eq!(Get::route(&location, None), Some(Get::App), "{location}");
    }
    assert_eq!(page::space_url(Some("pigeon.dev")), "/app/pigeon%2Edev");
    // What stays: the areas' other views, and their own pages.
    for path in [
        "/app/home",
        "/app/home/sessions",
        "/app/home/sessions/compare",
        "/app/docs/site",
        "/app/docs/site/sites",
        "/app/docs/site/visitors",
        "/app/docs/settings/code",
        "/app/docs/metrics/workers",
    ] {
        assert_eq!(Get::route(path, None), Some(Get::App), "{path}");
    }
}

/// An instance id with a `/`, such as the home instance `pigeon-security/platform`, stays one
/// path segment in the console URLs the server redirects to, as the shell encodes it.
#[test]
fn console_urls_encode_an_instance_id_with_a_slash() {
    use pigeon_capabilities::console::page;
    assert_eq!(
        page::url("pigeon-security/platform", "overview", None),
        "/app/pigeon-security%2Fplatform/overview"
    );
    assert_eq!(
        page::url("sandbox", "site", Some("visitors")),
        "/app/sandbox/site/visitors"
    );
    assert_eq!(
        page::space_url(Some("pigeon-security/platform")),
        "/app/pigeon-security%2Fplatform"
    );
    assert_eq!(page::segment("a b/c?d"), "a%20b%2Fc%3Fd");
}

/// Email and the lite data store (docs/plans/email.md): the data Worker's handler on a
/// stand-in (R2 as a map, D1 as SQLite, failures on demand), its read queries, the plan steps
/// with their DNS review, the record's rules, the tools' roles and the Email tab's fixtures.
mod email {
    use super::*;

    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use crate::data_worker_mail as mail;
    use pigeon_capabilities::instances::record::Instance;
    use pigeon_ingest::datastore::{self, EmailConfig, ForwardScope, Listed};
    use pigeon_ingest::index::Statement;

    /// Runs a future whose stand-ins answer at once.
    fn ready<F: std::future::Future>(f: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut f = std::pin::pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    fn sql_value(v: &Value) -> rusqlite::types::Value {
        use rusqlite::types::Value as S;
        match v {
            Value::Null => S::Null,
            Value::Bool(b) => S::Integer(i64::from(*b)),
            Value::Number(n) => n
                .as_i64()
                .map(S::Integer)
                .unwrap_or_else(|| S::Real(n.as_f64().unwrap_or(0.0))),
            Value::String(s) => S::Text(s.clone()),
            other => S::Text(other.to_string()),
        }
    }

    /// The data store with its bindings stood in: R2 a map, D1 an in-memory SQLite with the lite
    /// migrations applied; `fail_put` and `fail_db` make writes fail.
    struct Store {
        db: RefCell<rusqlite::Connection>,
        blobs: RefCell<BTreeMap<String, Vec<u8>>>,
        fail_put: Cell<bool>,
        fail_db: Cell<bool>,
        dry_run: Cell<bool>,
    }

    impl Store {
        fn new(config: Option<&EmailConfig>) -> Store {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute(datastore::MIGRATIONS_TABLE, []).unwrap();
            let store = Store {
                db: RefCell::new(db),
                blobs: RefCell::new(BTreeMap::new()),
                fail_put: Cell::new(false),
                fail_db: Cell::new(false),
                dry_run: Cell::new(false),
            };
            for m in datastore::MIGRATIONS {
                store.exec(datastore::migration_statements(m, "2026-11-26T00:00:00Z"));
            }
            if let Some(c) = config {
                store.exec(vec![datastore::config_statement(c, "2026-11-26T00:00:00Z")]);
            }
            store
        }

        fn exec(&self, statements: Vec<Statement>) {
            let mut db = self.db.borrow_mut();
            let tx = db.transaction().unwrap();
            for s in statements {
                let params: Vec<rusqlite::types::Value> = s.params.iter().map(sql_value).collect();
                tx.execute(&s.sql, rusqlite::params_from_iter(params))
                    .unwrap_or_else(|e| panic!("{}: {e}", s.sql));
            }
            tx.commit().unwrap();
        }

        fn rows(&self, s: &Statement) -> Vec<Value> {
            let db = self.db.borrow();
            let mut q = db
                .prepare(&s.sql)
                .unwrap_or_else(|e| panic!("{}: {e}", s.sql));
            let names: Vec<String> = q.column_names().iter().map(|n| n.to_string()).collect();
            let params: Vec<rusqlite::types::Value> = s.params.iter().map(sql_value).collect();
            q.query_map(rusqlite::params_from_iter(params), |row| {
                let mut out = serde_json::Map::new();
                for (i, name) in names.iter().enumerate() {
                    use rusqlite::types::ValueRef;
                    let v = match row.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(n) => json!(n),
                        ValueRef::Real(f) => json!(f),
                        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                        ValueRef::Blob(_) => Value::Null,
                    };
                    out.insert(name.clone(), v);
                }
                Ok(Value::Object(out))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        }

        fn count(&self, sql: &str) -> i64 {
            self.db.borrow().query_row(sql, [], |r| r.get(0)).unwrap()
        }
    }

    impl mail::Bindings for Store {
        async fn publish(
            &self,
            key: &str,
            bytes: &[u8],
            sha256: &str,
        ) -> Result<mail::Published, String> {
            if let Some(held) = self.blobs.borrow().get(key) {
                return if held == bytes {
                    Ok(mail::Published::Present)
                } else {
                    Err("R2 identity conflict".into())
                };
            }
            if self.dry_run.get() {
                return Ok(mail::Published::WouldCreate);
            }
            if self.fail_put.get() {
                return Err("R2 put failed".into());
            }
            // R2 checks the SHA-256 it is given.
            assert_eq!(datastore::sha256_hex(bytes), sha256, "{key}");
            self.blobs.borrow_mut().insert(key.into(), bytes.to_vec());
            Ok(mail::Published::Created)
        }

        async fn run(&self, statements: Vec<Statement>) -> Result<(), String> {
            if self.dry_run.get() {
                return Ok(());
            }
            if self.fail_db.get() {
                return Err("D1 batch failed".into());
            }
            self.exec(statements);
            Ok(())
        }

        async fn config(&self) -> Result<Option<EmailConfig>, String> {
            Ok(self
                .rows(&datastore::config_query())
                .first()
                .and_then(|r| serde_json::from_str(r["value"].as_str()?).ok()))
        }
    }

    /// pigeon.dev as the person set it up: the three listed addresses, cloudflare forwarded.
    fn pigeon_config() -> EmailConfig {
        EmailConfig {
            instance: "pigeon.dev".into(),
            domain: "pigeon.dev".into(),
            addresses: ["cloudflare", "buildkite", "apple"]
                .iter()
                .map(|l| Listed {
                    local: l.to_string(),
                    forward: (*l == "cloudflare").then(|| "person@example.com".to_string()),
                })
                .collect(),
            scope: ForwardScope::Listed,
            forward_to: None,
            recipient_mailboxes: false,
            forward_skip: Vec::new(),
        }
    }

    #[test]
    fn recipient_mailboxes_and_legacy_email_config() {
        let legacy_json = concat!(
            r#"{"instance":"home-a","domain":"example.test","addresses":["#,
            r#"{"local":"alerts","forward":"alerts@example.com"}],"scope":"listed","#,
            r#""forward_to":"user@example.com"}"#
        );
        let legacy: EmailConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(serde_json::to_string(&legacy).unwrap(), legacy_json);
        assert_eq!(
            legacy.digest(),
            datastore::sha256_hex(legacy_json.as_bytes())
        );
        assert_eq!(legacy.mailbox_for("new@example.test"), "catch-all");
        assert_eq!(legacy.forward_for("catch-all"), None);
        assert_eq!(
            legacy.forward_for("alerts").as_deref(),
            Some("alerts@example.com")
        );

        let config = EmailConfig {
            recipient_mailboxes: true,
            forward_skip: vec!["noisy".into()],
            addresses: Vec::new(),
            ..legacy
        };
        let store = Store::new(Some(&config));
        for (recipient, mailbox, forward) in [
            (
                "  <New+tag@EXAMPLE.TEST>  ",
                "new",
                Some("user@example.com"),
            ),
            ("NOISY+tag@example.test", "noisy", None),
            (
                "other@sub.example.test",
                "catch-all",
                Some("user@example.com"),
            ),
            ("other@example.org", "catch-all", Some("user@example.com")),
            (".bad@example.test", "catch-all", Some("user@example.com")),
            (
                "other+tag@bad@example.test",
                "catch-all",
                Some("user@example.com"),
            ),
            ("no address", "catch-all", Some("user@example.com")),
        ] {
            let raw = message("recipient mailbox", "sender@example.com");
            let result = stored(ready(mail::receive(
                &store,
                &incoming(&raw, recipient, "2026-11-26T09:00:00Z", &[]),
            )));
            assert_eq!(
                (result.mailbox.as_str(), result.forward.as_deref()),
                (mailbox, forward),
                "{recipient}"
            );
        }
        let raw = message("looped recipient mailbox", "sender@example.com");
        let result = stored(ready(mail::receive(
            &store,
            &incoming(
                &raw,
                "new@example.test",
                "2026-11-26T09:00:01Z",
                &["home-a"],
            ),
        )));
        assert!(result.looped && result.forward.is_none());
    }

    /// A message with a trusted Authentication-Results (Cloudflare's, first) and a forged one, an
    /// HTML part and a PDF attachment.
    fn message(subject: &str, from: &str) -> Vec<u8> {
        format!(
            "Authentication-Results: mx.cloudflare.net; spf=pass smtp.mailfrom={from}; \
             dkim=pass header.d=example.com; dmarc=pass header.from=example.com\r\n\
             Authentication-Results: mx.cloudflare.net.evil.example; dmarc=fail\r\n\
             From: Sender <{from}>\r\n\
             To: cloudflare@pigeon.dev\r\n\
             Subject: {subject}\r\n\
             Date: Thu, 26 Nov 2026 09:00:00 +0000\r\n\
             Message-ID: <{subject}@example.com>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
             --b1\r\nContent-Type: multipart/alternative; boundary=\"b2\"\r\n\r\n\
             --b2\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello from {subject}.\r\n\
             --b2\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
             <p>Hello <img src=\"https://tracker.example/p.gif\"></p>\r\n--b2--\r\n\
             --b1\r\nContent-Type: application/pdf\r\n\
             Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--b1--\r\n"
        )
        .into_bytes()
    }

    fn incoming<'a>(raw: &'a [u8], to: &'a str, at: &str, marks: &[&str]) -> mail::Incoming<'a> {
        let mut h = mail::Hasher::default();
        for chunk in raw.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(h.size(), raw.len() as u64);
        mail::Incoming {
            envelope_from: "sender@example.com",
            envelope_to: to,
            raw,
            content: h.finish(),
            loop_marks: marks.iter().map(|m| m.to_string()).collect(),
            received_at: at.into(),
        }
    }

    fn stored(v: mail::Verdict) -> mail::Stored {
        match v {
            mail::Verdict::Stored(s) => s,
            mail::Verdict::Reject(why) => panic!("rejected: {why}"),
        }
    }

    #[test]
    fn historical_imap_ranges_validate_origins_and_resume_exact_message_hashes() {
        use pigeon_ingest::backup_digest::BackupDigest;
        use pigeon_ingest::mail_backfill::imap::partial_literal_length;

        const CHUNK: usize = 1024 * 1024;
        for (chunks, expected) in [
            (
                26,
                "1e0ba53018630f739c0da47d3b1e5fb4893ddaa564a55ce7320c2b2ea416b057",
            ),
            (
                76,
                "cd2cb132858467e69b0cf78dd238932fee5b98c99bfd17d9453871790d137634",
            ),
        ] {
            let mut saved = BackupDigest::default();
            let mut literal = vec![0; CHUNK];
            for index in 0..chunks {
                let offset = (index * CHUNK) as u64;
                let frame = format!("* 7 FETCH (UID 29 BODY[]<{offset}> {{{CHUNK}}}");
                assert_eq!(
                    partial_literal_length(frame.as_bytes(), offset, CHUNK),
                    Some(CHUNK)
                );
                assert_eq!(
                    partial_literal_length(frame.as_bytes(), offset + 1, CHUNK),
                    None
                );
                assert_eq!(
                    partial_literal_length(frame.as_bytes(), offset, CHUNK - 1),
                    None
                );
                literal.fill(index as u8);
                saved.update(&literal).unwrap();
                if index == chunks / 2 {
                    let checkpoint = serde_json::to_vec(&saved).unwrap();
                    saved = serde_json::from_slice(&checkpoint).unwrap();
                }
            }
            let tail = [chunks as u8; 29];
            assert_eq!(saved.finish(&tail).as_deref(), Some(expected));
        }
    }

    #[test]
    fn historical_imap_list_reads_selectable_and_skipped_mailboxes() {
        use pigeon_ingest::mail_backfill::imap::parse_list;

        let transcript = [
            (br#"* LIST (\HasNoChildren) "/" "INBOX""#.as_slice(), None),
            (
                br#"* LIST (\HasNoChildren \Sent) "/" "Sent""#.as_slice(),
                None,
            ),
            (br#"* LIST (\Archive) "/" Archive"#.as_slice(), None),
            (br#"* LIST (\Junk) "/" "Spam""#.as_slice(), None),
            (br#"* LIST (\Trash) "/" "Trash""#.as_slice(), None),
            (br#"* LIST (\All) "/" "[Gmail]/All Mail""#.as_slice(), None),
            (
                br#"* LIST (\Noselect \HasChildren) "/" "Work""#.as_slice(),
                None,
            ),
            (br#"* LIST (\NonExistent) NIL "Absent""#.as_slice(), None),
            (
                br#"* LIST () "/" {13}"#.as_slice(),
                Some(b"Work/&ZeVnLA-".as_slice()),
            ),
        ];
        let folders: Vec<_> = transcript
            .into_iter()
            .map(|(line, literal)| parse_list(line, literal).unwrap())
            .collect();
        assert_eq!(
            folders
                .iter()
                .filter(|folder| folder.skip_reason.is_none())
                .map(|folder| folder.mailbox.as_str())
                .collect::<Vec<_>>(),
            [
                "INBOX",
                "Sent",
                "Archive",
                "Spam",
                "Trash",
                "[Gmail]/All Mail",
                "Work/日本"
            ]
        );
        assert_eq!(folders[1].special_use, ["\\Sent"]);
        assert_eq!(folders[5].special_use, ["\\All"]);
        assert_eq!(folders[6].skip_reason.as_deref(), Some("noselect"));
        assert_eq!(folders[7].skip_reason.as_deref(), Some("nonexistent"));
        assert_eq!(folders[8].raw, "Work/&ZeVnLA-");
        let escaped = parse_list(br#"* LIST () "/" "Quotes \"and\" &-""#, None).unwrap();
        assert_eq!(escaped.mailbox, r#"Quotes "and" &"#);
        assert!(parse_list(br#"* LIST () "/" {200}"#, Some(b"short")).is_none());
    }

    #[test]
    fn historical_imap_folders_resume_independently_and_discover_changes() {
        use pigeon_ingest::mail_backfill::imap::{Snapshot, parse_list, refresh_folders};

        let inbox = parse_list(br#"* LIST () "/" "INBOX""#, None).unwrap();
        let archive = parse_list(br#"* LIST (\Archive) "/" "Archive""#, None).unwrap();
        let added = parse_list(br#"* LIST (\Junk) "/" "Spam""#, None).unwrap();
        let skipped = parse_list(br#"* LIST (\Noselect) "/" "Work""#, None).unwrap();
        let mut folders = std::collections::BTreeMap::new();
        assert!(!refresh_folders(
            &mut folders,
            vec![inbox.clone(), archive.clone(), skipped.clone()]
        ));
        assert_eq!(
            folders.keys().map(String::as_str).collect::<Vec<_>>(),
            ["Archive", "INBOX", "Work"]
        );
        assert!(folders["Work"].done);
        let first = Snapshot {
            uid_validity: 7,
            high_uid: 44,
            messages: 2,
        };
        let folder = folders.get_mut("Archive").unwrap();
        assert!(folder.observe(first));
        folder.last_uid = 43;
        folder.epoch_examined = 1;
        let bytes = serde_json::to_vec(&folders).unwrap();
        let mut resumed: std::collections::BTreeMap<
            String,
            pigeon_ingest::mail_backfill::imap::FolderCursor,
        > = serde_json::from_slice(&bytes).unwrap();
        let folder = resumed.get_mut("Archive").unwrap();
        assert!(!folder.observe(Snapshot {
            high_uid: 45,
            messages: 3,
            ..first
        }));
        assert_eq!(folder.last_uid, 43);
        assert_eq!(folder.high_uid, 44);
        let inbox_cursor = resumed.get_mut("INBOX").unwrap();
        inbox_cursor.observe(first);
        inbox_cursor.last_uid = 44;
        inbox_cursor.done = true;
        let archive_cursor = resumed.get_mut("Archive").unwrap();
        assert!(archive_cursor.observe(Snapshot {
            uid_validity: 8,
            ..first
        }));
        assert_eq!(archive_cursor.last_uid, 0);
        assert_eq!(archive_cursor.epoch_examined, 0);
        archive_cursor.last_uid = 44;
        archive_cursor.done = true;
        assert_eq!(resumed["INBOX"].last_uid, 44);
        assert!(!refresh_folders(&mut resumed, vec![inbox, skipped, added]));
        assert_eq!(
            resumed["Archive"].skip_reason.as_deref(),
            Some("disappeared")
        );
        assert_eq!(
            resumed.iter().find(|(_, folder)| !folder.done).unwrap().0,
            "Spam"
        );
        assert!(resumed["INBOX"].done);
    }

    #[test]
    fn historical_mail_import_keeps_sources_and_recovers_an_uncommitted_message() {
        let store = Store::new(None);
        let raw = message("archive", "mail@example.com");
        let source = |mailbox: &str| pigeon_email::Source::Imap {
            server: "imap.gmail.com".into(),
            account: "mail@example.com".into(),
            mailbox: mailbox.into(),
            mailbox_raw: None,
            special_use: Vec::new(),
            uid_validity: 27,
            uid: 44,
        };
        let at = "2026-11-26T09:00:01Z";
        store.fail_db.set(true);
        assert!(ready(mail::import(&store, &raw, source("INBOX"), at)).is_err());
        assert_eq!(store.count("SELECT COUNT(*) FROM items"), 0);
        store.fail_db.set(false);
        let imported = ready(mail::import(&store, &raw, source("INBOX"), at)).unwrap();
        let id = imported.id;
        assert!(imported.duplicate);
        assert!(imported.parsed);
        assert_eq!(store.blobs.borrow()[&pigeon_ingest::blob_key(&id)], raw);
        let archive = source("Archive");
        let indexed = ready(mail::import_prepared(
            &store,
            pigeon_email::ContentRef::of(&raw),
            archive.clone(),
            mail::Published::Present,
            mail::ParsedMail::buffered(pigeon_email::parse(&raw, archive)),
            pigeon_ingest::managed_destination::blake3_hex(&raw),
            at,
        ))
        .unwrap();
        assert!(indexed.duplicate);
        ready(mail::import(&store, &raw, source("INBOX"), at)).unwrap();
        assert_eq!(store.count("SELECT COUNT(*) FROM emails"), 1);
        assert_eq!(store.count("SELECT COUNT(*) FROM items"), 2);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source = 'imap'"),
            2
        );
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source = 'email_attachment'"),
            1
        );
        assert_eq!(store.count("SELECT COUNT(*) FROM email_deliveries"), 0);
        let follow_up = message("follow-up", "mail@example.com");
        let second = pigeon_email::Source::Imap {
            server: "imap.gmail.com".into(),
            account: "mail@example.com".into(),
            mailbox: "Archive".into(),
            mailbox_raw: None,
            special_use: Vec::new(),
            uid_validity: 27,
            uid: 45,
        };
        let second_id = ready(mail::import(&store, &follow_up, second, at))
            .unwrap()
            .id;
        let query = datastore::ListQuery {
            limit: Some(1),
            ..Default::default()
        };
        assert!(store.rows(&datastore::list_query(&query)).is_empty());
        let imported = datastore::list_answer(
            &store.rows(&datastore::imported_list_query(&query)),
            query.limit,
        );
        assert_eq!(imported["messages"][0]["id"], second_id);
        assert_eq!(imported["messages"][0]["source"], "imap");
        assert_eq!(imported["messages"][0]["attachments"], 1);
        let next = datastore::ListQuery {
            cursor: imported["next"].as_str().map(str::to_string),
            ..query
        };
        assert!(
            datastore::call_problem(&datastore::DataCall::ListImported(next.clone())).is_none()
        );
        let older = store.rows(&datastore::imported_list_query(&next));
        assert_eq!(older[0]["item_id"], id);
        let detail = datastore::get_queries(&second_id);
        let files = store.rows(&detail[3]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["filename"], "invoice.pdf");
    }

    #[test]
    fn mail_retains_unparseable_raw_and_reparses_failed_items_idempotently() {
        let store = Store::new(None);
        let source = |uid| pigeon_email::Source::Imap {
            server: "imap.example.test".into(),
            account: "user@example.test".into(),
            mailbox: "INBOX".into(),
            mailbox_raw: None,
            special_use: Vec::new(),
            uid_validity: 1,
            uid,
        };
        let at = "2026-11-26T09:00:01Z";
        let invalid = b"\r\nBody with no headers.\r\n";
        let retained = ready(mail::import(&store, invalid, source(1), at)).unwrap();
        assert!(!retained.parsed);
        assert_eq!(
            retained.parse_failure,
            Some(pigeon_ingest::audit::MailParseFailure::MissingHeaders)
        );
        assert_eq!(
            store.blobs.borrow()[&pigeon_ingest::blob_key(&retained.id)],
            invalid
        );
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source = 'imap'"),
            1
        );
        assert!(!ready(mail::reparse(&store, &retained.id, invalid, source(1), at)).unwrap());

        let valid = message("restored", "user@example.test");
        let fixed = ready(mail::import(&store, &valid, source(2), at)).unwrap();
        // Simulate a receipt from an older parser that kept the same raw bytes without parts.
        store
            .db
            .borrow()
            .execute(
                "UPDATE items SET status = 'failed', error = 'no MIME' WHERE item_id = ?",
                [&fixed.id],
            )
            .unwrap();
        store
            .db
            .borrow()
            .execute("DELETE FROM emails WHERE item_id = ?", [&fixed.id])
            .unwrap();
        store
            .db
            .borrow()
            .execute(
                "DELETE FROM sightings WHERE source = 'email_attachment'",
                [],
            )
            .unwrap();
        assert!(ready(mail::reparse(&store, &fixed.id, &valid, source(2), at)).unwrap());
        assert!(ready(mail::reparse(&store, &fixed.id, &valid, source(2), at)).unwrap());
        assert_eq!(store.count("SELECT COUNT(*) FROM emails"), 1);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source = 'email_attachment'"),
            1
        );

        let list = datastore::list_answer(
            &store.rows(&datastore::imported_list_query(&Default::default())),
            None,
        );
        assert_eq!(list["messages"][0]["parse_status"], "parsed");
        assert_eq!(list["messages"][1]["parse_status"], "failed");
        assert_eq!(list["messages"][1]["parse_warnings"], json!([]));
    }

    #[test]
    fn large_mime_walk_recovers_exact_attachments_across_checkpoints() {
        use pigeon_email::stream::{Decode, MimeWalk, Role};
        use pigeon_ingest::{mail_digest::MailBlake3, managed_destination::blake3_hex};

        const WINDOW: usize = 1024 * 1024;
        const HEAD: &[u8] = b"Subject: synthetic message\r\n\
            Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
            --outer\r\nContent-Type: application/octet-stream\r\n\
            Content-Disposition: attachment; filename=first.bin\r\n\
            Content-Transfer-Encoding: base64\r\n\r\n";
        const TAIL: &[u8] = b"\r\n--outer\r\nContent-Type: application/octet-stream\r\n\
            Content-Disposition: attachment; filename=last.bin\r\n\
            Content-Transfer-Encoding: quoted-printable\r\n\r\n=00=FFplain=3D";

        for windows in [26, 76] {
            let encoded_len = WINDOW * windows + 4;
            let total = HEAD.len() + encoded_len + TAIL.len();
            let range = |start: usize, length: usize| {
                (start..start + length)
                    .map(|offset| {
                        if offset < HEAD.len() {
                            HEAD[offset]
                        } else if offset < HEAD.len() + encoded_len {
                            b"QUJD"[(offset - HEAD.len()) % 4]
                        } else {
                            TAIL[offset - HEAD.len() - encoded_len]
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let mut walk = MimeWalk::default();
            let mut address = MailBlake3::default();
            for offset in (0..total).step_by(WINDOW) {
                let length = WINDOW.min(total - offset);
                let input = range(offset, length);
                walk.update(&input, offset + length == total);
                address.update(&input);
                if offset == WINDOW * (windows / 2) {
                    walk = serde_json::from_slice(&serde_json::to_vec(&walk).unwrap()).unwrap();
                    address =
                        serde_json::from_slice(&serde_json::to_vec(&address).unwrap()).unwrap();
                }
            }
            assert_eq!(walk.offset, total as u64);
            assert_eq!(walk.warnings, ["missing_closing_boundary"]);
            assert_eq!(walk.bodies.len(), 2);
            assert_eq!(walk.bodies[0].start, HEAD.len() as u64);
            assert_eq!(walk.bodies[0].end, (HEAD.len() + encoded_len) as u64);
            assert_eq!(address.finish(), blake3_hex(&range(0, total)));
            let part = &walk.bodies[0];
            assert!(part.role == Role::Attachment);
            let mut decoder = Decode::default();
            let mut hash = mail::Hasher::default();
            for start in (part.start as usize..part.end as usize).step_by(WINDOW - 3) {
                let length = (WINDOW - 3).min(part.end as usize - start);
                let decoded = decoder.update(
                    part.encoding,
                    &range(start, length),
                    start + length == part.end as usize,
                );
                assert!(decoded.len() <= WINDOW);
                assert!(
                    decoded
                        .iter()
                        .enumerate()
                        .all(|(i, byte)| { *byte == b"ABC"[(hash.size() as usize + i) % 3] })
                );
                hash.update(&decoded);
                if start == part.start as usize {
                    decoder =
                        serde_json::from_slice(&serde_json::to_vec(&decoder).unwrap()).unwrap();
                }
            }
            assert!(!decoder.malformed);
            assert_eq!(hash.finish().size, (encoded_len / 4 * 3) as u64);
            let last = &walk.bodies[1];
            let mut decoder = Decode::default();
            let mut bytes = Vec::new();
            for offset in last.start..last.end {
                bytes.extend(decoder.update(
                    last.encoding,
                    &range(offset as usize, 1),
                    offset + 1 == last.end,
                ));
            }
            assert_eq!(bytes, b"\x00\xffplain=");
            assert!(!decoder.malformed);
        }
    }

    #[test]
    fn mail_keeps_later_attachments_after_recoverable_mime_damage() {
        let raw = b"Subject: \xFF =?utf-8?Q?unterminated\r\n\
            Content-Type: multipart/mixed; boundary=x\r\n\r\n\
            --x\r\nContent-Type: application/octet-stream\r\n\
            Content-Disposition: attachment; filename=unknown.bin\r\n\
            Content-Transfer-Encoding: example-unknown\r\n\r\nraw part\r\n\
            --x\r\nContent-Type: application/octet-stream\r\n\
            Content-Disposition: attachment; filename=malformed.bin\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nZHJvcA===!\r\n\
            --x\r\nContent-Type: application/octet-stream\r\n\
            Content-Disposition: attachment; filename=last.bin\r\n\r\nlast part";
        let store = Store::new(None);
        let source = pigeon_email::Source::Imap {
            server: "imap.example.test".into(),
            account: "user@example.test".into(),
            mailbox: "INBOX".into(),
            mailbox_raw: None,
            special_use: Vec::new(),
            uid_validity: 1,
            uid: 1,
        };
        let at = "2026-11-26T09:00:01Z";
        let imported = ready(mail::import(&store, raw, source, at)).unwrap();
        assert!(imported.parsed);
        let rows: Vec<_> = datastore::get_queries(&imported.id)
            .iter()
            .map(|query| store.rows(query))
            .collect();
        let answer =
            datastore::get_answer(&rows[0], &rows[1], &rows[2], &rows[3], None, None).unwrap();
        assert_eq!(answer["parse_status"], "warnings");
        let warnings = answer["parse_warnings"].as_array().unwrap();
        for class in [
            "non_ascii_header",
            "unresolved_encoded_word",
            "unknown_transfer_encoding",
            "malformed_transfer_encoding",
            "unterminated",
        ] {
            assert!(
                warnings.contains(&json!(class)),
                "missing {class}: {warnings:?}"
            );
        }
        let attachments = answer["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 3);
        for (name, want) in [
            ("unknown.bin", &b"raw part"[..]),
            ("last.bin", &b"last part"[..]),
        ] {
            let file = attachments
                .iter()
                .find(|file| file["filename"] == name)
                .unwrap();
            let key = file["key"].as_str().unwrap();
            assert_eq!(store.blobs.borrow()[key], want);
        }
    }

    #[test]
    fn proton_mailbox_filter_keeps_same_message_in_each_export_folder() {
        let store = Store::new(None);
        let raw = message("archive", "user@example.test");
        let at = "2026-11-26T09:00:01Z";
        for mailbox in ["Sent", "Archive/日本", "Trash"] {
            let source = pigeon_email::Source::ProtonExport {
                account: "user@example.test".into(),
                export_id: "batch-one".into(),
                entry: format!("{mailbox}/message.eml"),
                mailbox: Some(mailbox.into()),
            };
            ready(mail::import(&store, &raw, source, at)).unwrap();
            let query = datastore::ListQuery {
                mailbox: Some(mailbox.into()),
                ..Default::default()
            };
            let rows = store.rows(&datastore::proton_export_list_query(&query));
            assert_eq!(rows.len(), 1);
            assert_eq!(
                datastore::list_answer(&rows, None)["messages"][0]["mailbox"],
                mailbox
            );
        }
        assert_eq!(store.count("SELECT COUNT(*) FROM emails"), 1);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source='proton_export'"),
            3
        );
    }

    #[test]
    fn proton_and_imap_reuse_blobs_already_in_the_bucket() {
        let store = Store::new(None);
        let raw = message("archive", "user@example.test");
        let pdf = b"%PDF-1.4\n";
        let attachment = datastore::sha256_hex(pdf);
        let raw_id = datastore::sha256_hex(&raw);
        store
            .blobs
            .borrow_mut()
            .insert(pigeon_ingest::blob_key(&raw_id), raw.clone());
        store
            .blobs
            .borrow_mut()
            .insert(pigeon_ingest::blob_key(&attachment), pdf.to_vec());
        let proton = pigeon_email::Source::ProtonExport {
            account: "user@example.test".into(),
            export_id: "batch-one".into(),
            entry: "message.eml".into(),
            mailbox: None,
        };
        let at = "2026-11-26T09:00:01Z";
        store.dry_run.set(true);
        let dry_raw = message("missing", "user@example.test");
        let missing = ready(mail::import(&store, &dry_raw, proton.clone(), at)).unwrap();
        assert!(!missing.duplicate);
        assert_eq!(missing.bytes_written, 0);
        let dry = ready(mail::import(&store, &raw, proton.clone(), at)).unwrap();
        assert!(dry.duplicate);
        assert_eq!(dry.bytes_written, 0);
        assert_eq!(store.blobs.borrow().len(), 2);
        assert_eq!(store.count("SELECT COUNT(*) FROM sightings"), 0);
        store.dry_run.set(false);
        let imported = ready(mail::import(&store, &raw, proton.clone(), at)).unwrap();
        assert!(imported.duplicate);
        assert!(imported.bytes_written > 0);
        assert!(
            store
                .blobs
                .borrow()
                .contains_key(&pigeon_ingest::blob_key(&attachment))
        );
        let replayed = ready(mail::import(&store, &raw, proton, at)).unwrap();
        assert_eq!(replayed.bytes_written, 0);
        let imap = pigeon_email::Source::Imap {
            server: "imap.example.test".into(),
            account: "other@example.test".into(),
            mailbox: "INBOX".into(),
            mailbox_raw: None,
            special_use: Vec::new(),
            uid_validity: 1,
            uid: 2,
        };
        let reused = ready(mail::import(&store, &raw, imap, at)).unwrap();
        assert!(reused.duplicate);
        assert_eq!(reused.bytes_written, 0);
        assert_eq!(store.count("SELECT COUNT(*) FROM emails"), 1);
        let query = datastore::ListQuery::default();
        let imap = store.rows(&datastore::imported_list_query(&query));
        assert_eq!(imap.len(), 1);
        assert_eq!(imap[0]["source"], "imap");
        let rows = store.rows(&datastore::proton_export_list_query(&query));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["source"], "proton_export");
        assert_eq!(
            datastore::list_answer(&rows, None)["messages"][0]["mailbox"],
            "INBOX"
        );
    }

    /// The handler on a stand-in: a listed address lands in its mailbox and anything else in
    /// catch-all; the bytes are stored once, by their SHA-256 hashed as they stream, with the
    /// record rows of ingest.md decision 3; a duplicate adds only a sighting; the trusted sender
    /// checks are recorded; a store failure rejects; forwarding is listed-only by default, `all`
    /// when set, and never loops; the log names no content.
    #[test]
    fn email_handler_stores_files_and_forwards() {
        let config = pigeon_config();
        let store = Store::new(Some(&config));
        let raw = message("first", "billing@example.com");

        // A listed address, its case and a +tag ignored.
        let s = stored(ready(mail::receive(
            &store,
            &incoming(
                &raw,
                "Cloudflare+billing@PIGEON.dev",
                "2026-11-26T09:00:01Z",
                &[],
            ),
        )));
        assert_eq!(s.mailbox, "cloudflare");
        assert!(!s.duplicate && !s.looped);
        assert_eq!(s.item_id, datastore::sha256_hex(&raw));
        assert_eq!(s.size, raw.len() as u64);
        assert_eq!(s.forward.as_deref(), Some("person@example.com"));
        let key = pigeon_ingest::blob_key(&s.item_id);
        assert_eq!(store.blobs.borrow()[&key], raw);
        assert!(
            store
                .blobs
                .borrow()
                .contains_key(&format!("derived/{}/text.txt", s.item_id))
        );
        // The PDF and the HTML are blobs of their own; the PDF an item whose parent is the message.
        assert_eq!(store.count("SELECT COUNT(*) FROM items"), 2);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM items WHERE kind = 'email' AND status = 'stored'"),
            1
        );
        assert_eq!(
            store.count(&format!(
                "SELECT COUNT(*) FROM items WHERE parent_id = '{}' AND filename = 'invoice.pdf' \
                 AND kind = 'document'",
                s.item_id
            )),
            1
        );
        let sighting = &store.rows(&Statement {
            sql: "SELECT * FROM sightings WHERE source = 'email_routing'".into(),
            params: vec![],
        })[0];
        assert_eq!(sighting["source"], "email_routing");
        assert_eq!(sighting["locator"], "cloudflare+billing@pigeon.dev");
        let extra: Value = serde_json::from_str(sighting["extra"].as_str().unwrap()).unwrap();
        // Cloudflare's own header, not the forged one that only looks like it.
        assert_eq!(
            extra,
            json!({ "mailbox": "cloudflare", "auth": { "spf": "pass", "dkim": "pass", "dmarc": "pass" } })
        );
        let email = &store.rows(&Statement {
            sql: "SELECT subject, \"from\", fingerprint, html_ref, text_ref FROM emails".into(),
            params: vec![],
        })[0];
        assert_eq!(email["subject"], "first");
        assert!(
            email["from"]
                .as_str()
                .unwrap()
                .contains("billing@example.com")
        );
        assert_eq!(email["fingerprint"].as_str().unwrap().len(), 64);
        assert!(store.blobs.borrow().contains_key(&pigeon_ingest::blob_key(
            email["html_ref"].as_str().unwrap()
        )));

        // An unknown address, and another domain, land in catch-all, which forwards nothing by
        // default.
        let other = message("second", "news@example.org");
        let s2 = stored(ready(mail::receive(
            &store,
            &incoming(&other, "nobody@pigeon.dev", "2026-11-26T09:00:02Z", &[]),
        )));
        assert_eq!(
            (s2.mailbox.as_str(), s2.forward.as_deref()),
            ("catch-all", None)
        );
        assert_eq!(config.mailbox_for("apple@another.example"), "catch-all");
        assert_eq!(config.mailbox_for("not an address"), "catch-all");

        // The same bytes again, to another address: no new item, no new email row, one more
        // sighting.
        let blobs_before = store.blobs.borrow().len();
        let s3 = stored(ready(mail::receive(
            &store,
            &incoming(&raw, "apple@pigeon.dev", "2026-11-26T09:00:03Z", &[]),
        )));
        assert!(s3.duplicate);
        assert_eq!(s3.mailbox, "apple");
        assert_eq!(s3.forward, None, "apple has no destination");
        assert_eq!(store.blobs.borrow().len(), blobs_before);
        // Three items: both messages and the PDF they both carry, stored once.
        assert_eq!(store.count("SELECT COUNT(*) FROM items"), 3);
        assert_eq!(store.count("SELECT COUNT(*) FROM emails"), 2);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM sightings WHERE source = 'email_routing'"),
            3
        );
        let detail = datastore::get_queries(&s2.item_id);
        assert_eq!(store.rows(&detail[3])[0]["filename"], "invoice.pdf");

        // Forwarding scope `all` with a default destination forwards catch-all too.
        let all = EmailConfig {
            scope: ForwardScope::All,
            forward_to: Some("inbox@example.com".into()),
            ..config.clone()
        };
        assert_eq!(
            all.forward_for("catch-all").as_deref(),
            Some("inbox@example.com")
        );
        assert_eq!(
            all.forward_for("apple").as_deref(),
            Some("inbox@example.com")
        );
        assert_eq!(
            all.forward_for("cloudflare").as_deref(),
            Some("person@example.com")
        );
        assert_eq!(config.forward_for("catch-all"), None);
        assert_eq!(
            all.destinations(),
            ["inbox@example.com", "person@example.com"]
        );
        let all_store = Store::new(Some(&all));
        let s4 = stored(ready(mail::receive(
            &all_store,
            &incoming(&other, "x@pigeon.dev", "2026-11-26T09:00:04Z", &[]),
        )));
        assert_eq!(s4.forward.as_deref(), Some("inbox@example.com"));

        // A message that already passed through this instance's forward is stored, not forwarded.
        let back = message("looped", "billing@example.com");
        let s5 = stored(ready(mail::receive(
            &store,
            &incoming(
                &back,
                "cloudflare@pigeon.dev",
                "2026-11-26T09:00:05Z",
                &["pigeon.dev"],
            ),
        )));
        assert!(s5.looped && s5.forward.is_none());
        // Another instance's mark is not this one's.
        let s6 = stored(ready(mail::receive(
            &store,
            &incoming(
                &back,
                "cloudflare@pigeon.dev",
                "2026-11-26T09:00:06Z",
                &["incumbent-a"],
            ),
        )));
        assert!(!s6.looped && s6.forward.is_some());

        // What became of each is recorded; a failed forward too, with Cloudflare's reason cut
        // short, never the destination or the content.
        let dest = s.forward.clone().unwrap();
        let refused = mail::forward_error(
            &format!(
                "Error: destination address {dest} is not\n verified; also cc Other@Example.com"
            ),
            &dest,
        );
        assert_eq!(
            refused,
            "Email Routing refused the forward: destination address [address] is not verified; \
             also cc [address]"
        );
        assert!(!refused.contains(&dest) && !refused.contains("Hello"));
        assert_eq!(
            mail::forward_error("", &dest),
            "Email Routing refused the forward"
        );
        let long = mail::forward_error(&"é".repeat(400), &dest);
        assert_eq!(long.chars().count(), mail::FORWARD_ERROR_MAX + 1);
        assert!(long.ends_with('…'));
        store.exec(vec![
            mail::delivery_row(
                &s,
                "cloudflare@pigeon.dev",
                "2026-11-26T09:00:07Z",
                "forward_failed",
                Some(&refused),
            ),
            mail::delivery_row(
                &s5,
                "cloudflare@pigeon.dev",
                "2026-11-26T09:00:08Z",
                "loop",
                None,
            ),
        ]);
        let q = datastore::status_queries();
        let outcomes = store.rows(&q[1]);
        assert_eq!(outcomes[0]["outcome"], "forward_failed");
        assert_eq!(
            outcomes[0]["last_error"], refused,
            "the email status tool's deliveries say why a forward failed"
        );
        assert_eq!(outcomes[1]["outcome"], "loop");
        assert!(outcomes[1]["last_error"].is_null());
        let line = mail::log_line(&s.item_id, s.size, &s.mailbox, "forwarded");
        assert!(!line.contains("billing") && !line.contains("Hello") && !line.contains("first"));

        // Failures: storing the bytes or the rows rejects, so the sender gets a bounce; nothing is
        // half-written as the record.
        let fresh = message("third", "a@example.com");
        store.fail_put.set(true);
        let v = ready(mail::receive(
            &store,
            &incoming(&fresh, "apple@pigeon.dev", "2026-11-26T09:01:00Z", &[]),
        ));
        assert_eq!(v, mail::Verdict::Reject(mail::NOT_STORED.into()));
        store.fail_put.set(false);
        store.fail_db.set(true);
        let v = ready(mail::receive(
            &store,
            &incoming(&fresh, "apple@pigeon.dev", "2026-11-26T09:01:01Z", &[]),
        ));
        assert_eq!(v, mail::Verdict::Reject(mail::NOT_STORED.into()));
        store.fail_db.set(false);
        assert_eq!(
            store.count("SELECT COUNT(*) FROM emails WHERE subject = 'third'"),
            0
        );

        // Off by default: without the configuration the plan writes, every message is rejected.
        let off = Store::new(None);
        let v = ready(mail::receive(
            &off,
            &incoming(&raw, "cloudflare@pigeon.dev", "2026-11-26T09:02:00Z", &[]),
        ));
        assert_eq!(v, mail::Verdict::Reject(mail::NOT_SET_UP.into()));
        assert!(off.blobs.borrow().is_empty());

        // Not MIME: kept as received, marked failed, never bounced for a parser bug.
        let junk = b"\x00\x01 not mail".to_vec();
        let s7 = stored(ready(mail::receive(
            &store,
            &incoming(&junk, "apple@pigeon.dev", "2026-11-26T09:03:00Z", &[]),
        )));
        assert_eq!(
            store.count(&format!(
                "SELECT COUNT(*) FROM items WHERE item_id = '{}' AND status = 'failed'",
                s7.item_id
            )),
            1
        );
    }

    /// The signed read ops' queries on the stand-in: mailboxes with counts, a page of mail newest
    /// first with a cursor, filters by mailbox and sender, one message with its HTML marked for
    /// sandboxed rendering and its attachments; and the ops refuse what is not theirs to read.
    #[test]
    fn email_read_ops_answer_from_the_record() {
        use datastore::{DataCall, ListQuery, call_problem};
        let config = pigeon_config();
        let store = Store::new(Some(&config));
        let mut ids = Vec::new();
        for (i, (to, from)) in [
            ("cloudflare@pigeon.dev", "billing@example.com"),
            ("buildkite@pigeon.dev", "ci@buildkite.example"),
            ("spam@pigeon.dev", "win@prize.example"),
        ]
        .iter()
        .enumerate()
        {
            let raw = message(&format!("m{i}"), from);
            let s = stored(ready(mail::receive(
                &store,
                &incoming(&raw, to, &format!("2026-11-26T10:00:0{i}Z"), &[]),
            )));
            ids.push(s.item_id);
        }
        let boxes = store.rows(&datastore::mailboxes_query());
        let merged = pigeon_capabilities::email::merge_mailboxes(&config, &json!(boxes));
        let counts: Vec<(String, u64)> = merged
            .iter()
            .map(|m| {
                (
                    m["mailbox"].as_str().unwrap().to_string(),
                    m["count"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            counts,
            [
                ("cloudflare".into(), 1),
                ("buildkite".into(), 1),
                ("apple".into(), 0),
                ("catch-all".into(), 1)
            ]
        );

        // Newest first, a page of two, then the rest by cursor.
        let page =
            |q: &ListQuery| datastore::list_answer(&store.rows(&datastore::list_query(q)), q.limit);
        let first = page(&ListQuery {
            limit: Some(2),
            ..Default::default()
        });
        let got: Vec<&str> = first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(got, [ids[2].as_str(), ids[1].as_str()]);
        let next = first["next"].as_str().unwrap().to_string();
        let second = page(&ListQuery {
            limit: Some(2),
            cursor: Some(next),
            ..Default::default()
        });
        assert_eq!(second["messages"][0]["id"], ids[0].as_str());
        assert!(second["next"].is_null());
        let m = &second["messages"][0];
        assert_eq!(m["sender_check"], "pass");
        assert_eq!(m["attachments"], 1);
        assert_eq!(m["from"]["address"], "billing@example.com");
        assert_eq!(m["mailbox"], "cloudflare");

        let by_box = page(&ListQuery {
            mailbox: Some("catch-all".into()),
            ..Default::default()
        });
        assert_eq!(by_box["messages"].as_array().unwrap().len(), 1);
        let by_domain = page(&ListQuery {
            from: Some("BUILDKITE.example".into()),
            ..Default::default()
        });
        assert_eq!(by_domain["messages"][0]["id"], ids[1].as_str());

        // One message.
        let qs = datastore::get_queries(&ids[0]);
        let html_ref = store.rows(&qs[1])[0]["html_ref"]
            .as_str()
            .unwrap()
            .to_string();
        let html =
            String::from_utf8(store.blobs.borrow()[&pigeon_ingest::blob_key(&html_ref)].clone())
                .unwrap();
        let text = String::from_utf8(
            store.blobs.borrow()[&format!("derived/{}/text.txt", ids[0])].clone(),
        )
        .unwrap();
        let got = datastore::get_answer(
            &store.rows(&qs[0]),
            &store.rows(&qs[1]),
            &store.rows(&qs[2]),
            &store.rows(&qs[3]),
            Some(text),
            Some(html),
        )
        .unwrap();
        assert_eq!(got["subject"], "m0");
        assert_eq!(got["html"]["render"], "sandboxed");
        assert_eq!(got["html"]["remote_images"], "blocked");
        assert!(got["text"].as_str().unwrap().contains("Hello from m0"));
        assert_eq!(got["attachments"][0]["filename"], "invoice.pdf");
        assert!(
            got["attachments"][0]["key"]
                .as_str()
                .unwrap()
                .starts_with("blobs/sha256/")
        );
        assert_eq!(got["sightings"][0]["sender_check"], "pass");
        assert!(
            datastore::get_answer(&[], &[], &[], &[], None, None).is_none(),
            "no such item"
        );

        // What the ops refuse before any query.
        for (call, why) in [
            (DataCall::Get { id: "../x".into() }, "64 hex"),
            (
                DataCall::Object {
                    key: "staging/x".into(),
                },
                "blobs/",
            ),
            (
                DataCall::Object {
                    key: "blobs/../config".into(),
                },
                "blobs/",
            ),
            (
                DataCall::Objects {
                    prefix: "ingest/".into(),
                    cursor: None,
                    limit: None,
                },
                "blobs/",
            ),
            (
                DataCall::List(ListQuery {
                    limit: Some(500),
                    ..Default::default()
                }),
                "limit",
            ),
            (
                DataCall::List(ListQuery {
                    cursor: Some("x".into()),
                    ..Default::default()
                }),
                "cursor",
            ),
        ] {
            assert!(
                call_problem(&call).is_some_and(|p| p.contains(why)),
                "{call:?}"
            );
        }
        assert!(
            call_problem(&DataCall::Objects {
                prefix: "derived/".into(),
                cursor: None,
                limit: None
            })
            .is_none()
        );
        // The call core signs names its instance and op.
        let body = serde_json::to_value(datastore::CallRequest {
            instance: "pigeon.dev".into(),
            call: DataCall::List(ListQuery {
                mailbox: Some("apple".into()),
                ..Default::default()
            }),
        })
        .unwrap();
        assert_eq!(
            body,
            json!({ "instance": "pigeon.dev", "call": { "op": "list", "mailbox": "apple" } })
        );

        // The D1 schema is ingest.md decision 3's, column for column.
        let columns = |table: &str| -> Vec<String> {
            store
                .rows(&Statement {
                    sql: format!("SELECT name FROM pragma_table_info('{table}')"),
                    params: vec![],
                })
                .iter()
                .map(|r| r["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            columns("items"),
            [
                "item_id",
                "sha256",
                "blake3",
                "size",
                "media_type",
                "kind",
                "filename",
                "text_sha256",
                "parent_id",
                "first_seen",
                "status",
                "error",
                "version",
                "parse_warnings"
            ]
        );
        assert_eq!(
            columns("sightings"),
            [
                "item_id", "source", "account", "locator", "seen_at", "extra"
            ]
        );
        assert_eq!(
            columns("emails"),
            [
                "item_id",
                "schema",
                "fingerprint",
                "message_id",
                "in_reply_to",
                "references",
                "subject",
                "date",
                "from",
                "to",
                "cc",
                "bcc",
                "reply_to",
                "sender",
                "delivered_to",
                "headers",
                "signals",
                "text_ref",
                "html_ref"
            ]
        );
        // And it refuses a database holding the ingest runner's dedupe index.
        assert!(datastore::migration_refusal(&["blobs".into(), "sightings".into()]).is_some());
        assert!(datastore::migration_refusal(&["items".into()]).is_none());
        assert_eq!(
            datastore::pending_migrations(&["0001_record".into()])
                .into_iter()
                .map(|migration| migration.id)
                .collect::<Vec<_>>(),
            [
                "0002_operations",
                "0003_mail_import_lineage",
                "0004_backup_progress",
                "0005_ingest_grants",
                "0006_immutable_multipart",
                "0007_ingest_index",
                "0008_data_browse",
                "0010_archive_delete",
                "0013_compact_browse_history",
                "0014_mail_parse_warnings",
                "0015_export",
                "0016_export_lanes",
                "0017_export_failure_samples",
                "0018_export_large"
            ]
        );
    }

    /// pigeon.dev's record with the lite store and email.
    fn pigeon_record(extra: Value) -> Instance {
        let mut v = json!({
            "id": "pigeon.dev", "title": "pigeon.dev", "account": { "kind": "home" },
            "zones": ["pigeon.dev"],
            "capabilities": {
                "data": { "tier": "lite" },
                "email": { "addresses": [
                    { "local": "cloudflare", "forward": "person@example.com" },
                    { "local": "buildkite" }, { "local": "apple" }
                ] }
            }
        });
        if let (Some(base), Some(more)) = (v.as_object_mut(), extra.as_object()) {
            for (k, x) in more {
                base.insert(k.clone(), x.clone());
            }
        }
        serde_json::from_value(v).unwrap()
    }

    fn rec(
        id: &str,
        name: &str,
        kind: &str,
        content: &str,
    ) -> pigeon_capabilities::instances::data_plan::DnsRecord {
        pigeon_capabilities::instances::data_plan::DnsRecord {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
            content: content.into(),
        }
    }

    #[test]
    fn catalog_split_reclaims_only_derived_tables_after_verified_cutover() {
        use pigeon_capabilities::instances::{
            data_plan::{SeenData, catalog_cleanup, data_steps},
            plan::{Ledger, Step, describe, digest},
        };
        use pigeon_ingest::datastore;

        let instance = pigeon_record(json!({
            "id": "home-a",
            "account": { "kind": "linked", "account_id": "00000000000000000000000000000001" },
            "zones": ["home-a.test"],
            "capabilities": { "data": { "placement": "own_worker" } }
        }));
        let primary = "home-a-data";
        let catalog = "home-a-data-catalog";
        let legacy = SeenData {
            bucket_exists: true,
            database: Some("main-id".into()),
            database_bytes: Some(10_000_000_000),
            tables: datastore::LEGACY_CATALOG_TABLES
                .iter()
                .map(|table| table.to_string())
                .chain(
                    [
                        "index_blobs",
                        "archive_deletions",
                        "archive_delete_jobs",
                        "archive_delete_audit",
                        "items",
                    ]
                    .into_iter()
                    .map(str::to_string),
                )
                .collect(),
            applied: datastore::MIGRATIONS
                .iter()
                .map(|m| m.id.to_string())
                .collect(),
            worker_exists: true,
            artifact: Some("new-artifact".into()),
            ..Default::default()
        };
        let mut ledger = Ledger {
            buckets: vec![primary.into()],
            databases: vec![primary.into()],
            workers: vec![(primary.into(), "old-module".into())],
            ..Default::default()
        };
        let steps = data_steps(&instance, &legacy, &ledger, None);
        assert!(steps.iter().any(|step| matches!(step,
            Step::Migrate { database, .. } if database == catalog)));
        assert!(!steps.iter().any(|step| matches!(step,
            Step::Migrate { database, .. } if database == primary)));
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, Step::DropLegacyCatalog { .. }))
        );
        assert!(
            catalog_cleanup(&instance, &legacy, &ledger)
                .iter()
                .any(Step::stops)
        );

        ledger.databases.push(catalog.into());
        let mut cutover = SeenData {
            catalog: Some("catalog-id".into()),
            catalog_applied: datastore::CATALOG_MIGRATIONS
                .iter()
                .map(|m| m.id.to_string())
                .collect(),
            ..legacy
        };
        assert!(
            catalog_cleanup(&instance, &cutover, &ledger)
                .iter()
                .any(Step::stops)
        );
        cutover.bound_catalog = cutover.catalog.clone();
        let needs_worker_update = catalog_cleanup(&instance, &cutover, &ledger);
        assert!(needs_worker_update.iter().any(Step::stops));
        assert!(!needs_worker_update.iter().any(Step::changes));
        cutover.catalog_cleanup_supported = true;
        let cleanup = catalog_cleanup(&instance, &cutover, &ledger);
        let [
            Step::DataCapacity { warn: true, .. },
            Step::DropLegacyCatalog {
                database, tables, ..
            },
        ] = cleanup.as_slice()
        else {
            panic!("{cleanup:?}");
        };
        assert_eq!(database, primary);
        assert_eq!(tables, datastore::LEGACY_CATALOG_TABLES);
        assert!(
            describe(&cleanup)
                .iter()
                .any(|line| line.as_str().unwrap().contains("drop 13 derived tables"))
        );
        let measured = pigeon_capabilities::instances::data_plan::catalog_cleanup_measurements(
            &["browse_entries".into(), "browse_nodes".into()],
            &json!({"main": {"tables": [{
                "table": "browse_entries", "row_count": 20, "row_count_exact": false,
                "estimated_payload_bytes": 624,
            }]}}),
        );
        assert_eq!(
            measured,
            [
                json!(
                    "browse_entries (at least 20 rows, 624 estimated payload bytes at the row-count floor)"
                ),
                json!("browse_nodes (row count unavailable, byte estimate unavailable)"),
            ]
        );
        cutover.archive_deletion_active = true;
        let blocked = catalog_cleanup(&instance, &cutover, &ledger);
        assert!(blocked.iter().any(Step::stops));
        assert!(!blocked.iter().any(Step::changes));
        cutover.archive_deletion_active = false;
        let mut running = cutover.clone();
        running.catalog_cleanup_active = true;
        running.archive_maintenance_held = true;
        let duplicate = catalog_cleanup(&instance, &running, &ledger);
        assert!(!duplicate.iter().any(Step::changes));
        assert!(describe(&duplicate).iter().any(|line| {
            line.as_str()
                .unwrap()
                .contains("cleanup is already running")
        }));
        let mut interrupted = cutover.clone();
        interrupted
            .tables
            .retain(|name| !datastore::LEGACY_CATALOG_TABLES.contains(&name.as_str()));
        interrupted.archive_maintenance_held = true;
        let recovery = catalog_cleanup(&instance, &interrupted, &ledger);
        assert!(recovery.iter().any(
            |step| matches!(step, Step::DropLegacyCatalog { tables, .. } if tables.is_empty())
        ));
        assert!(describe(&recovery).iter().any(|line| {
            line.as_str()
                .unwrap()
                .contains("release an interrupted archive maintenance trigger")
        }));
        cutover.database_bytes = Some(9_999_900_000);
        let same = catalog_cleanup(&instance, &cutover, &ledger);
        assert_eq!(
            digest(&instance, "account", &cleanup),
            digest(&instance, "account", &same)
        );
    }

    #[test]
    fn data_capacity_notice_separates_watermark_from_allocated_limit() {
        use pigeon_capabilities::instances::{
            data_plan::{SeenData, data_steps},
            plan::{Ledger, Step, describe, digest},
        };

        let instance = pigeon_record(json!({
            "id": "home-a",
            "account": { "kind": "linked", "account_id": "00000000000000000000000000000001" },
            "capabilities": { "data": { "placement": "own_worker" } }
        }));
        let ledger = Ledger::default();
        let mut seen = SeenData {
            database_bytes: Some(9_100_000_000),
            catalog_bytes: Some(10_000_000_000),
            catalog_used_bytes: Some(9_000_000_000),
            ..Default::default()
        };
        let fallback = data_steps(&instance, &seen, &ledger, None);
        assert!(fallback.iter().any(|step| matches!(
            step,
            Step::DataCapacity {
                used_bytes: None,
                warn: true,
                ..
            }
        )));
        seen.database_used_bytes = Some(8_800_000_000);
        let measured = data_steps(&instance, &seen, &ledger, None);
        assert!(measured.iter().any(|step| matches!(
            step,
            Step::DataCapacity {
                used_bytes: Some(8_800_000_000),
                warn: false,
                ..
            }
        )));
        assert!(describe(&measured).iter().any(|line| {
            line.as_str().is_some_and(|line| {
                line.contains("8800000000 used bytes")
                    && line.contains("near the 10 GB D1 limit")
                    && !line.contains("capacity watermark")
            })
        }));
        assert!(describe(&measured).iter().any(|line| {
            line.as_str().is_some_and(|line| {
                line.contains("at or above the 9 GB capacity watermark")
                    && line.contains("at or above the 10 GB D1 limit")
            })
        }));
        assert_eq!(
            digest(&instance, "account", &fallback),
            digest(&instance, "account", &measured)
        );
    }

    /// The data store's and email's plan steps: the dry run reads the zone first. With no MX the
    /// plan makes everything and routes the catch-all; a live foreign MX stops it; old Fastmail and
    /// Proton records are listed one by one as stale, to replace, and nothing not shown is touched;
    /// what was made is the ledger's; applying is refused for anything but the store's own Worker.
    #[test]
    fn email_plan_steps_read_the_zone_first() {
        use pigeon_capabilities::instances::data_plan::{
            SeenData, SeenDestination, data_refusal, data_steps, dns_review,
        };
        use pigeon_capabilities::instances::plan::{
            Ledger, PlatformOwned, Step, describe, digest, record,
        };
        let r = pigeon_record(json!({}));
        let owned = PlatformOwned {
            workers: vec!["pigeon-platform".into(), "pigeon-sites".into()],
            hosts: vec!["platform.pigeon.dev".into()],
            apex: "pigeon.dev".into(),
        };
        let fresh = SeenData {
            artifact: Some("a".repeat(64)),
            zone_id: Some("zone1".into()),
            ..Default::default()
        };

        // Nothing there and no MX: every resource, then routing.
        let steps = data_steps(&r, &fresh, &Ledger::default(), Some(&owned));
        let kinds: Vec<&str> = steps
            .iter()
            .map(|s| match s {
                Step::CreateBucket { .. } => "bucket",
                Step::CreateDatabase { .. } => "database",
                Step::Migrate { .. } => "migrate",
                Step::UploadDataWorker { .. } => "worker",
                Step::Pending { .. } => "pending",
                Step::WriteEmailConfig { .. } => "config",
                Step::EnableEmailRouting { .. } => "routing",
                Step::SetCatchAll { .. } => "catch-all",
                Step::AddDestination { .. } => "destination",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "bucket",
                "database",
                "migrate",
                "worker",
                "pending",
                "config",
                "routing",
                "catch-all",
                "destination",
                "pending"
            ]
        );
        assert!(steps.iter().all(|s| !s.stops()));
        assert!(matches!(&steps[3], Step::UploadDataWorker { name, .. } if name == "pigeon-data"));
        assert!(
            matches!(&steps[7], Step::SetCatchAll { worker, zone, .. } if worker == "pigeon-data" && zone == "pigeon.dev")
        );
        assert!(data_refusal(&r, &steps, Some(&owned)).is_none());
        let lines = describe(&steps);
        assert!(lines[4].as_str().unwrap().contains("B2 backup"));
        assert!(
            lines[9]
                .as_str()
                .unwrap()
                .starts_with("pending: forward destination person@example.com")
        );

        // A live foreign MX: stop, change nothing about mail.
        let foreign = SeenData {
            dns: vec![rec(
                "mx1",
                "pigeon.dev",
                "MX",
                "in1-smtp.messagingengine.com",
            )],
            ..fresh.clone()
        };
        let steps = data_steps(&r, &foreign, &Ledger::default(), Some(&owned));
        let stop = steps.iter().find(|s| s.stops()).unwrap();
        assert!(
            matches!(stop, Step::Blocked { why } if why.contains("live MX") && why.contains("messagingengine"))
        );
        assert!(!steps.iter().any(|s| matches!(
            s,
            Step::EnableEmailRouting { .. }
                | Step::RemoveStaleDns { .. }
                | Step::SetCatchAll { .. }
        )));
        assert!(data_refusal(&r, &steps, Some(&owned)).is_some());

        // The old MX are gone; their TXT and DKIM remain: each listed, stale, to replace.
        let zone = vec![
            rec(
                "t1",
                "pigeon.dev",
                "TXT",
                "\"v=spf1 include:spf.messagingengine.com include:_spf.protonmail.ch ~all\"",
            ),
            rec(
                "t2",
                "fm1._domainkey.pigeon.dev",
                "CNAME",
                "fm1.pigeon.dev.dkim.fmhosted.com",
            ),
            rec(
                "t3",
                "protonmail._domainkey.pigeon.dev",
                "CNAME",
                "protonmail.domainkey.abc.domains.proton.ch",
            ),
            rec("t4", "pigeon.dev", "TXT", "protonmail-verification=abc123"),
            rec(
                "t5",
                "_dmarc.pigeon.dev",
                "TXT",
                "v=DMARC1; p=quarantine; rua=mailto:x@dmarc.example",
            ),
            rec("t6", "pigeon.dev", "TXT", "google-site-verification=keep"),
            rec("t7", "www.pigeon.dev", "CNAME", "pigeon.dev"),
        ];
        let review = dns_review("pigeon.dev", &zone);
        let stale: Vec<&str> = review.stale.iter().map(|(r, _)| r.id.as_str()).collect();
        assert_eq!(stale, ["t1", "t2", "t3", "t4"]);
        assert_eq!(
            review.kept.len(),
            1,
            "the DMARC policy naming no old provider stays"
        );
        assert!(review.foreign_mx.is_empty());
        let with_stale = SeenData {
            dns: zone,
            ..fresh.clone()
        };
        let steps = data_steps(&r, &with_stale, &Ledger::default(), Some(&owned));
        let removals: Vec<&str> = steps
            .iter()
            .filter_map(|s| match s {
                Step::RemoveStaleDns { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            removals,
            ["t1", "t2", "t3", "t4"],
            "only what the plan shows"
        );
        let shown = describe(&steps);
        assert!(shown.iter().any(|l| {
            l.as_str()
                .unwrap()
                .starts_with("stale, to replace: delete TXT pigeon.dev \"v=spf1")
        }));
        assert!(
            shown
                .iter()
                .any(|l| l.as_str().unwrap().contains("_dmarc.pigeon.dev")
                    && l.as_str().unwrap().contains("kept"))
        );
        // Removals come before routing is turned on, so Cloudflare's SPF is the only one.
        let at = |f: &dyn Fn(&Step) -> bool| steps.iter().position(f).unwrap();
        assert!(
            at(&|s| matches!(s, Step::RemoveStaleDns { .. }))
                < at(&|s| matches!(s, Step::EnableEmailRouting { .. }))
        );
        // A Cloudflare MX means routing is already on: not foreign.
        assert!(
            dns_review(
                "pigeon.dev",
                &[rec("m", "pigeon.dev", "MX", "route1.mx.cloudflare.net")]
            )
            .foreign_mx
            .is_empty()
        );

        // Applied once, recorded in the ledger: the next plan is all in place.
        let mut ledger = Ledger::default();
        let first = data_steps(&r, &fresh, &ledger, Some(&owned));
        for s in &first {
            record(&mut ledger, s);
        }
        assert_eq!(ledger.databases, ["pigeon-data"]);
        assert_eq!(ledger.email_zones, ["pigeon.dev"]);
        let module = match &first[3] {
            Step::UploadDataWorker { module, .. } => module.clone(),
            _ => unreachable!(),
        };
        let config = pigeon_capabilities::email::config(&r).unwrap();
        let done = SeenData {
            bucket_exists: true,
            database: Some("db1".into()),
            tables: vec![
                "items".into(),
                "sightings".into(),
                "emails".into(),
                "migrations".into(),
            ],
            applied: datastore::MIGRATIONS
                .iter()
                .map(|m| m.id.to_string())
                .collect(),
            worker_exists: true,
            config_digest: Some(config.digest()),
            routing_enabled: true,
            catch_all: Some("pigeon-data".into()),
            destinations: vec![SeenDestination {
                email: "person@example.com".into(),
                verified: true,
            }],
            ..fresh.clone()
        };
        let again = data_steps(&r, &done, &ledger, Some(&owned));
        assert!(
            again.iter().all(|s| !s.changes() && !s.stops()),
            "{again:?}"
        );
        assert!(
            ledger
                .workers
                .contains(&("pigeon-data".to_string(), module))
        );
        // An unverified destination is pending, and does not stop the plan.
        let pending = SeenData {
            destinations: vec![SeenDestination {
                email: "person@example.com".into(),
                verified: false,
            }],
            ..done.clone()
        };
        assert!(data_steps(&r, &pending, &ledger, Some(&owned)).iter().any(
            |s| matches!(s, Step::Pending { what, .. } if what.contains("person@example.com"))
        ));
        // Adding an address changes only the configuration row: no DNS, no routing.
        let more = pigeon_capabilities::email::with_address(&r, "github", false).unwrap();
        let changed: Vec<Step> = data_steps(&more, &done, &ledger, Some(&owned))
            .into_iter()
            .filter(|s| s.changes())
            .collect();
        assert!(
            matches!(changed.as_slice(), [Step::WriteEmailConfig { .. }]),
            "{changed:?}"
        );
        // Someone else's resources are conflicts; the catch-all of another Worker too.
        let theirs = SeenData {
            catch_all: Some("other".into()),
            ..done.clone()
        };
        assert!(
            data_steps(&r, &theirs, &Ledger::default(), Some(&owned))
                .iter()
                .any(|s| matches!(s, Step::Conflict { what, .. } if what == "catch-all"))
        );
        // No build yet: blocked, saying how to make one.
        let unbuilt = SeenData {
            artifact: None,
            ..fresh.clone()
        };
        assert!(
            data_steps(&r, &unbuilt, &Ledger::default(), Some(&owned))
                .iter()
                .any(|s| matches!(s, Step::Blocked { why } if why.contains("no build")))
        );
        // The store's Worker is never a platform Worker.
        let clash = PlatformOwned {
            workers: vec!["pigeon-data".into()],
            ..owned.clone()
        };
        assert!(matches!(
            data_steps(&r, &fresh, &Ledger::default(), Some(&clash)).as_slice(),
            [Step::Blocked { .. }]
        ));
        // A record without the store plans nothing, so its digest is as before.
        let plain = pigeon_record(json!({ "capabilities": {} }));
        assert!(data_steps(&plain, &fresh, &Ledger::default(), Some(&owned)).is_empty());
        assert_eq!(
            digest(&plain, "acc", &[]),
            digest(
                &plain,
                "acc",
                &data_steps(&plain, &fresh, &Ledger::default(), None)
            )
        );

        // The backup, once the record names its bucket: queues, the notification, the key.
        let backed = pigeon_record(json!({ "capabilities": {
            "data": { "tier": "lite", "backup": { "bucket": "pigeon-backup-pigeon-data",
                "endpoint": "https://s3.eu-central-003.backblazeb2.com", "region": "eu-central-003" } },
            "email": {}
        } }));
        let steps = data_steps(&backed, &fresh, &Ledger::default(), Some(&owned));
        let queues: Vec<(&str, Option<&str>)> = steps
            .iter()
            .filter_map(|s| match s {
                Step::CreateQueue { name, consumer, .. } => {
                    Some((name.as_str(), consumer.as_deref()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            queues,
            [
                ("pigeon-data-backup-dlq", None),
                ("pigeon-data-backup", None)
            ]
        );
        assert!(steps.iter().any(|s| matches!(s, Step::AddBucketNotification { queue, .. } if queue == "pigeon-data-backup")));
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, Step::QueueBackupInventory { .. }))
        );
        assert!(steps.iter().any(
            |s| matches!(s, Step::Pending { why, .. } if why.contains("DATA_B2_PIGEON_DATA"))
        ));
        let ready = SeenData {
            backup_key: true,
            ..fresh.clone()
        };
        let steps = data_steps(&backed, &ready, &Ledger::default(), Some(&owned));
        let existing = steps
            .iter()
            .find(|s| matches!(s, Step::QueueBackupInventory { .. }))
            .expect("inventory is queued when the key exists");
        let mut ledger = Ledger::default();
        record(&mut ledger, existing);
        assert!(
            !data_steps(&backed, &ready, &ledger, Some(&owned))
                .iter()
                .any(|s| matches!(s, Step::QueueBackupInventory { .. }))
        );

        // The upload's metadata and body: the bindings the Worker reads, every module.
        use pigeon_capabilities::data_store::Backup;
        use pigeon_capabilities::instances::data_plan::{
            WorkerBindings, artifact_digest, multipart, worker_metadata,
        };
        let b = Backup {
            bucket: "pigeon-backup-pigeon-data".into(),
            endpoint: "https://s3.eu-central-003.backblazeb2.com".into(),
            region: "eu-central-003".into(),
        };
        let meta = worker_metadata(
            "shim.mjs",
            &WorkerBindings {
                instance: "pigeon.dev",
                bucket: "pigeon-data",
                database_id: "db1",
                catalog_id: None,
                data_key: "k",
                mail_import: true,
                backup: Some((&b, "store1", "DATA_B2_PIGEON_DATA")),
            },
        );
        let names: Vec<&str> = meta["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "DATA",
                "DB",
                "INSTANCE",
                "DATA_KEY",
                "MAIL_IMPORT_INSTANCE",
                "MAIL_IMPORT_KEY",
                "BACKUP",
                "B2_KEYS"
            ]
        );
        assert_eq!(meta["bindings"][4]["text"], "pigeon.dev");
        assert_eq!(meta["bindings"][5]["type"], "inherit");
        let parts = vec![
            (
                "shim.mjs".to_string(),
                "application/javascript+module".to_string(),
                b"js".to_vec(),
            ),
            (
                "index.wasm".to_string(),
                "application/wasm".to_string(),
                vec![0, 97, 115, 109],
            ),
        ];
        let body = multipart("XYZ", &meta, &parts);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"index.wasm\"") && text.ends_with("--XYZ--\r\n"));
        assert_ne!(
            artifact_digest(&[("a", b"1")]),
            artifact_digest(&[("a", b"2")])
        );

        // The home token for these steps never reaches past its zone for DNS and routing.
        use pigeon_capabilities::instances::data_apply::{PURPOSE, policies};
        let perms = pigeon_capabilities::split::purpose_permissions(PURPOSE).unwrap();
        let p = policies(Some(perms), "zone1").unwrap();
        assert_eq!(p.len(), 2);
        assert!(p[1].permissions.iter().any(|x| x == "DNS Write"));
        assert!(!p[0].permissions.iter().any(|x| x.starts_with("DNS")));
        assert!(pigeon_capabilities::split::CORE_ONLY_PURPOSES.contains(&PURPOSE));
        assert!(policies(Some(perms), "").is_err());
    }

    /// The record's rules for `data` and `email`, the record changes the two write tools propose,
    /// and the roles the tools need: reads are viewer's, writes operator's.
    #[test]
    fn email_record_rules_and_tool_roles() {
        // A record's capability problems: the catalogue's, and its declarations' rules
        // (console::options), as `record::validate` finds both.
        let problems = |r: &pigeon_capabilities::instances::record::Instance| -> Vec<String> {
            let mut out = pigeon_capabilities::catalogue::problems(r);
            out.extend(
                pigeon_capabilities::console::options::problems(r)
                    .into_iter()
                    .map(|p| p.message),
            );
            out
        };
        use pigeon_capabilities::email::{self, with_address, with_forward};
        use pigeon_capabilities::membership::{Role, tool_need};

        let r = pigeon_record(json!({}));
        assert!(problems(&r).is_empty(), "{:?}", problems(&r));
        assert!(email::enabled(&r));
        let c = email::config(&r).unwrap();
        assert_eq!(c.domain, "pigeon.dev");
        assert_eq!(
            email::mailbox_names(&c),
            ["cloudflare", "buildkite", "apple", "catch-all"]
        );
        assert_eq!(email::FIRST_ADDRESSES, ["cloudflare", "buildkite", "apple"]);
        assert_eq!(
            pigeon_capabilities::data_store::store_name(&r),
            "pigeon-data"
        );

        for (extra, why) in [
            (json!({ "capabilities": { "email": {} } }), "needs \"data\""),
            (
                json!({ "capabilities": { "data": { "tier": "full" } } }),
                "not built yet",
            ),
            (
                json!({ "capabilities": { "data": {}, "email": { "addresses": [{ "local": "catch-all" }] } } }),
                "not a listed address",
            ),
            (
                json!({ "capabilities": { "data": {}, "email": { "addresses": [{ "local": "a" }, { "local": "a" }] } } }),
                "listed twice",
            ),
            (
                json!({ "capabilities": { "data": {}, "email": { "addresses": [{ "local": "a", "forward": "nope" }] } } }),
                "not a forward destination",
            ),
            (
                json!({ "capabilities": { "data": {}, "email": { "domain": "other.example" } } }),
                "not one of the instance's zones",
            ),
            (
                json!({ "capabilities": { "data": { "addresses": [{ "local": "a" }] } } }),
                "does not accept a domain",
            ),
            (
                json!({ "capabilities": { "data": { "backup": { "bucket": "b2b", "endpoint": "https://evil.example", "region": "x" } } } }),
                "backblazeb2.com",
            ),
        ] {
            let got = problems(&pigeon_record(extra.clone()));
            assert!(got.iter().any(|p| p.contains(why)), "{extra}: {got:?}");
        }
        // On a linked instance with a zone (docs/plans/linked-data.md): either placement, the
        // store named for the instance, mail on its zone.
        let linked = |extra: Value| {
            let mut base = json!({ "id": "incumbent-a", "worker": "incumbent-a",
                "account": { "kind": "linked", "account_id": null }, "zones": ["incumbent-a.test"] });
            if let (Some(b), Some(more)) = (base.as_object_mut(), extra.as_object()) {
                for (k, x) in more {
                    b.insert(k.clone(), x.clone());
                }
            }
            pigeon_record(base)
        };
        for placement in ["inline", "own_worker"] {
            let r = linked(json!({ "capabilities": {
                "data": { "placement": placement }, "email": {} } }));
            assert!(problems(&r).is_empty(), "{placement}: {:?}", problems(&r));
            assert_eq!(email::config(&r).unwrap().domain, "incumbent-a.test");
            assert_eq!(
                pigeon_capabilities::data_store::store_name(&r),
                "incumbent-a-data"
            );
        }
        for (extra, why) in [
            // No zone: no mail. Data alone needs none.
            (
                json!({ "zones": [], "capabilities": { "data": {}, "email": {} } }),
                "Email needs a domain",
            ),
            // Inline runs in the instance's Worker, which the record must name.
            (
                json!({ "worker": null, "capabilities": { "data": { "placement": "inline" } } }),
                "choose own_worker",
            ),
            // Email runs where the store runs.
            (
                json!({ "capabilities": { "data": { "placement": "inline" },
                    "email": { "placement": "own_worker" } } }),
                "Email runs where the data store runs",
            ),
            // Linked backups require a dedicated Jobs audit destination.
            (
                json!({ "capabilities": { "data": { "backup": { "bucket": "b2-bucket",
                    "endpoint": "https://s3.eu-central-003.backblazeb2.com", "region": "eu-central-003" } } } }),
                "separate approved Jobs audit bucket",
            ),
        ] {
            let got = problems(&linked(extra.clone()));
            assert!(got.iter().any(|p| p.contains(why)), "{extra}: {got:?}");
        }
        let backed = linked(json!({ "capabilities": {
            "data": { "backup": { "bucket": "b2-bucket",
                "endpoint": "https://s3.eu-central-003.backblazeb2.com",
                "region": "eu-central-003" } },
            "jobs": { "audit_bucket": "linked-jobs-audit" }
        } }));
        let mut metadata = json!({ "bindings": [] });
        pigeon_capabilities::instances::data_plan::bind_backup_audit(&mut metadata, &backed);
        assert_eq!(
            metadata["bindings"][0],
            json!({
                "type": "r2_bucket", "name": "JOBS_AUDIT", "bucket_name": "linked-jobs-audit"
            })
        );
        let alone = linked(json!({ "zones": [], "capabilities": { "data": {} } }));
        assert!(problems(&alone).is_empty(), "{:?}", problems(&alone));
        // Home's placement stays read-only: its own Worker, pigeon-data.
        let moved = pigeon_record(json!({ "capabilities": { "data": { "placement": "inline" } } }));
        assert!(
            problems(&moved).iter().any(|p| p.contains("read-only")),
            "{:?}",
            problems(&moved)
        );
        // Off by default: a record without them has neither, and every view and tool is hidden.
        let off = pigeon_record(json!({ "capabilities": {} }));
        assert!(!email::enabled(&off) && email::config(&off).is_none());
        assert!(email::instance_tools(&off).unwrap().views.is_empty());
        assert_eq!(email::instance_tools(&r).unwrap().views[0].area, "email");
        // The settings read back as written, so record digests are stable.
        let back: Instance = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back, r);

        // An address is a record change; a forward change too, and scope only through it.
        let added = with_address(&r, "GitHub", false).unwrap();
        assert!(
            added.capabilities["data-email"]
                .addresses
                .iter()
                .any(|a| a.local == "github")
        );
        assert!(with_address(&r, "apple", false).is_err());
        assert!(with_address(&r, "catch-all", false).is_err());
        let removed = with_address(&r, "apple", true).unwrap();
        assert_eq!(removed.capabilities["data-email"].addresses.len(), 2);
        let fwd = with_forward(&r, Some("apple"), Some("me@example.com"), None).unwrap();
        assert_eq!(
            email::config(&fwd).unwrap().forward_for("apple").as_deref(),
            Some("me@example.com")
        );
        let all = with_forward(&r, None, Some("me@example.com"), Some(ForwardScope::All)).unwrap();
        let c = email::config(&all).unwrap();
        assert_eq!(
            (c.scope, c.forward_for("catch-all").as_deref()),
            (ForwardScope::All, Some("me@example.com"))
        );
        let cleared = with_forward(&r, Some("cloudflare"), None, None).unwrap();
        assert_eq!(
            email::config(&cleared).unwrap().forward_for("cloudflare"),
            None
        );
        assert!(with_forward(&r, Some("nobody"), Some("me@example.com"), None).is_err());
        assert!(with_forward(&r, None, Some("not-an-address"), None).is_err());
        assert!(problems(&all).is_empty());

        // Roles: the reads are viewer's with exactly their arguments; the writes operator's.
        let i = json!({ "instance": "pigeon.dev" });
        assert_eq!(
            tool_need("data-email", "data_email_status", &i),
            Some(Role::Viewer)
        );
        assert_eq!(
            tool_need("data-email", "data_email_mailboxes", &i),
            Some(Role::Viewer)
        );
        assert_eq!(
            tool_need(
                "data-email",
                "data_email_list",
                &json!({ "instance": "pigeon.dev", "mailbox": "apple", "cursor": "x" })
            ),
            Some(Role::Viewer)
        );
        assert_eq!(
            tool_need(
                "data-email",
                "data_email_get",
                &json!({ "instance": "pigeon.dev", "id": "a" })
            ),
            Some(Role::Viewer)
        );
        assert_eq!(
            tool_need(
                "data-email",
                "data_email_list",
                &json!({ "instance": "pigeon.dev", "account": "x" })
            ),
            Some(Role::Operator),
            "an argument outside the read's is not a read"
        );
        assert_eq!(
            tool_need(
                "data-email",
                "data_email_address_set",
                &json!({ "instance": "pigeon.dev", "local": "x" })
            ),
            Some(Role::Operator)
        );
        assert_eq!(
            tool_need(
                "data-email",
                "data_email_forward_set",
                &json!({ "instance": "pigeon.dev", "scope": "all" })
            ),
            Some(Role::Operator)
        );
        // The storage data-store source is a read too, bound to the instance.
        assert_eq!(
            tool_need(
                "storage",
                "data_read_get_object",
                &json!({ "instance": "pigeon.dev", "key": "blobs/x", "source": "data" })
            ),
            Some(Role::Viewer)
        );
        use pigeon_capabilities::data_read::{Source, source_of};
        assert_eq!(source_of(&r, &json!({})), Ok(Source::Data));
        assert_eq!(source_of(&r, &json!({ "source": "s3" })), Ok(Source::S3));
        assert!(source_of(&r, &json!({ "source": "r2" })).is_err());
        // On the instance endpoint, the email tools take only their own arguments.
        use pigeon_capabilities::instances::tools::bind_global;
        assert!(
            bind_global(
                "pigeon.dev",
                Some(&r),
                "data_email_list",
                &json!({ "mailbox": "apple" })
            )
            .is_ok()
        );
        assert!(
            bind_global(
                "pigeon.dev",
                Some(&r),
                "data_email_list",
                &json!({ "account": "x" })
            )
            .is_err()
        );
        assert!(bind_global("pigeon.dev", Some(&off), "data_email_list", &json!({})).is_err());
    }

    /// The Email tab's fixtures are what the read ops answer for the stand-in's mail, so fixture
    /// mode shows the shapes the code sends.
    #[test]
    fn email_tab_fixtures_match_the_read_ops() {
        let config = pigeon_config();
        let store = Store::new(Some(&config));
        let mut ids = Vec::new();
        for (i, (to, from)) in [
            ("cloudflare@pigeon.dev", "billing@example.com"),
            ("hello@pigeon.dev", "win@prize.example"),
        ]
        .iter()
        .enumerate()
        {
            let raw = message(&format!("Fixture {i}"), from);
            let s = stored(ready(mail::receive(
                &store,
                &incoming(&raw, to, &format!("2026-11-26T12:00:0{i}Z"), &[]),
            )));
            ids.push(s.item_id);
        }
        let mailboxes = json!({
            "instance": "home",
            "mailboxes": pigeon_capabilities::email::merge_mailboxes(&config, &json!(store.rows(&datastore::mailboxes_query()))),
        });
        let mut list = datastore::list_answer(
            &store.rows(&datastore::list_query(&Default::default())),
            None,
        );
        list["instance"] = json!("home");
        let qs = datastore::get_queries(&ids[0]);
        let html_ref = store.rows(&qs[1])[0]["html_ref"]
            .as_str()
            .unwrap()
            .to_string();
        let html =
            String::from_utf8(store.blobs.borrow()[&pigeon_ingest::blob_key(&html_ref)].clone())
                .unwrap();
        let text = String::from_utf8(
            store.blobs.borrow()[&format!("derived/{}/text.txt", ids[0])].clone(),
        )
        .unwrap();
        let get = datastore::get_answer(
            &store.rows(&qs[0]),
            &store.rows(&qs[1]),
            &store.rows(&qs[2]),
            &store.rows(&qs[3]),
            Some(text),
            Some(html),
        )
        .unwrap();
        // `PIGEON_WRITE_FIXTURES=1` rewrites them from this scenario.
        if std::env::var_os("PIGEON_WRITE_FIXTURES").is_some() {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/console/web/fixtures");
            for (name, v) in [
                ("data_email_mailboxes.home.json", &mailboxes),
                ("data_email_list.home.json", &list),
                ("data_email_get.home.json", &get),
            ] {
                std::fs::write(
                    dir.join(name),
                    serde_json::to_string_pretty(v).unwrap() + "\n",
                )
                .unwrap();
            }
        }
        for (name, want, recorded) in [
            (
                "data_email_mailboxes.home.json",
                &mailboxes,
                include_str!(
                    "../../src/capabilities/src/console/web/fixtures/data_email_mailboxes.home.json"
                ),
            ),
            (
                "data_email_list.home.json",
                &list,
                include_str!(
                    "../../src/capabilities/src/console/web/fixtures/data_email_list.home.json"
                ),
            ),
            (
                "data_email_get.home.json",
                &get,
                include_str!(
                    "../../src/capabilities/src/console/web/fixtures/data_email_get.home.json"
                ),
            ),
        ] {
            let recorded: Value = serde_json::from_str(recorded).unwrap();
            assert_eq!(&recorded, want, "{name}: regenerate it from this scenario");
        }
        // The home fixture record enables the tab, and its manifest sends it.
        let homes: Value = serde_json::from_str(include_str!(
            "../../src/capabilities/src/console/web/fixtures/instances_list.json"
        ))
        .unwrap();
        let home: Instance = serde_json::from_value(homes[0].clone()).unwrap();
        assert!(pigeon_capabilities::email::enabled(&home));
        let manifest: Value = serde_json::from_str(include_str!(
            "../../src/capabilities/src/console/web/fixtures/console_manifest.home.json"
        ))
        .unwrap();
        assert!(
            manifest["areas"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["id"] == "email" && a["views"][0]["id"] == "mailboxes")
        );
    }
}

#[test]
fn owned_source_credential_binding_contains_only_generation_and_scope_metadata() {
    use pigeon_capabilities::{
        ingest::connections,
        instances::{data_plan, record::Instance},
    };

    let record: Instance = serde_json::from_value(json!({
        "id": "linked", "title": "Linked",
        "account": { "kind": "linked", "account_id": "a".repeat(32) },
        "data": { "ingest": {
            "connections": {
                "origin": { "provider": "backblaze", "name": "origin",
                    "region": "us-west-004", "bucket": "history-source", "prefix": "2025/" }
            },
            "source_generations": { "origin": "B".repeat(43) }
        } }
    }))
    .unwrap();
    let bindings = connections::owned_bindings(&record).unwrap();
    assert_eq!(bindings.len(), 1);
    let reference = connections::owned_reference(&record, "origin")
        .unwrap()
        .unwrap();
    assert_eq!(bindings[0].reference, reference);
    assert_eq!(bindings[0].prefix, "2025/");
    assert_eq!(
        bindings[0].endpoint().as_deref(),
        Some("https://s3.us-west-004.backblazeb2.com")
    );
    assert!(
        connections::owned_reference(&record, "unknown")
            .unwrap()
            .is_none()
    );

    let mut metadata = json!({"bindings":[]});
    data_plan::bind_owned_ingest_sources(&mut metadata, &bindings, "owning-store");
    assert_eq!(
        metadata["bindings"][1],
        json!({
            "type": "secrets_store_secret", "name": bindings[0].slot,
            "store_id": "owning-store", "secret_name": bindings[0].slot,
        })
    );
    let configured: Vec<pigeon_ingest::source_credentials::Bound> =
        serde_json::from_str(metadata["bindings"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(configured, bindings);

    let mut changed = serde_json::to_value(&record).unwrap();
    changed["data"]["ingest"]["source_generations"]["origin"] = json!("C".repeat(43));
    let changed: Instance = serde_json::from_value(changed).unwrap();
    let next = connections::owned_bindings(&changed).unwrap();
    assert_eq!(next[0].reference.scope, bindings[0].reference.scope);
    assert_ne!(next[0].slot, bindings[0].slot);
}

#[test]
fn owned_source_grant_limits_reference_prefix_object_and_duration() {
    use pigeon_ingest::source_credentials::{self as source, Bound, Reference, RunGrant};

    let reference = Reference {
        name: "history".into(),
        scope: "S".repeat(43),
        generation: "G".repeat(43),
    };
    let bound = Bound {
        reference: reference.clone(),
        slot: "INGEST_SRC_EXAMPLE".into(),
        provider: "digitalocean".into(),
        owner: Some("team".into()),
        region: "tor1".into(),
        bucket: "history-bucket".into(),
        prefix: "archives/".into(),
    };
    let grant = RunGrant {
        instance: "linked".into(),
        run: "a".repeat(32),
        reference,
        prefix: "archives/2025/".into(),
        keys: None,
        issued_ms: 10_000,
        expires_ms: 130_000,
    };
    let key = b"data-worker-signing-key";
    let token = source::issue(&grant, key, 10_000).unwrap();
    assert_eq!(
        source::authenticate(&token, key, "linked", 70_000),
        Some(grant.clone())
    );
    assert!(source::authenticate(&token, key, "someone-else", 70_000).is_none());
    assert!(source::authenticate(&token, key, "linked", 130_000).is_none());
    assert!(source::authenticate(&token, b"another-key", "linked", 70_000).is_none());
    assert!(pigeon_ingest::managed_destination::verify(&token, key, "linked", 70_000).is_none());
    assert!(grant.permits(&bound, "archives/2025/index.zip"));
    assert!(!grant.permits(&bound, "archives/index.zip"));
    assert!(!grant.permits(&bound, "archives/2025/../index.zip"));
    let exact = RunGrant {
        keys: Some(vec!["archives/2025/index.zip".into()]),
        ..grant.clone()
    };
    let token = source::issue(&exact, key, 10_000).unwrap();
    assert_eq!(
        source::authenticate(&token, key, "linked", 70_000),
        Some(exact.clone())
    );
    assert!(exact.permits(&bound, "archives/2025/index.zip"));
    assert_eq!(
        source::key_refusal(&exact, &bound, "archives/2025/other.zip"),
        Some("outside_keys")
    );
    let mut changed = bound;
    changed.reference.generation = "N".repeat(43);
    assert!(!grant.permits(&changed, "archives/2025/index.zip"));
    assert_eq!(grant.get_lifetime(10_000), Some(60));
    assert_eq!(grant.get_lifetime(128_500), Some(1));
    assert_eq!(grant.get_lifetime(129_900), None);
}

/// Approval cards on Home (docs/plans/console-approvals-home.md): the console calls only the card
/// routes the plan lists, reads `app_cards`, and its card renderer approves only through
/// `card-approve`.
#[test]
fn console_cards_routes_and_approve() {
    use pigeon_capabilities::console::page;
    let asset = |name: &str| {
        page::ASSETS
            .iter()
            .find(|(path, ..)| path.ends_with(name))
            .unwrap_or_else(|| panic!("the shell loads {name}"))
            .2
    };
    let shell = asset("/shell.js");
    let plan = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/plans/console-approvals-home.md"
    ))
    .unwrap();
    // Every card route the shell may call is one the plan's contract lists, and the shell calls
    // no other path under /console/card/.
    let routes = js_array(shell, "const CARD_ROUTES");
    assert_eq!(routes, ["propose", "update", "check", "discard"]);
    for r in &routes {
        assert!(
            plan.contains(&format!("`/console/card/{r}`")),
            "/console/card/{r} is not in the plan"
        );
    }
    let scripts: String = page::ASSETS
        .iter()
        .filter(|(path, ..)| path.ends_with(".js"))
        .map(|(_, _, body)| *body)
        .collect();
    assert_eq!(
        scripts.matches("/console/card/").count(),
        1,
        "one card call, in the shell's cardPost"
    );
    assert!(shell.contains("fetch(`/console/card/${route}`"));
    // The open cards are read with app_cards, which is on the shell's list.
    assert!(
        js_array(shell, "const READS")
            .iter()
            .any(|r| r == "app_cards")
    );
    assert!(shell.contains("op(\"app_cards\""));
    // card-approve is a write the shell sends; the card actions are never sent alone.
    let writes = js_array(shell, "const WRITES");
    assert!(writes.iter().any(|w| w == "card-approve"));
    let card_writes = js_array(shell, "const CARD_WRITES");
    for name in [
        "instance-put",
        "linked-relink",
        "data-ingest-connection-key-set",
        "secret-set",
        "token-issue",
    ] {
        assert!(
            card_writes.iter().any(|w| w == name),
            "{name} is a card's write"
        );
        assert!(!writes.iter().any(|w| w == name), "{name} is sent alone");
    }
    // The card renderer in Needs you makes no write but card-approve (in the shell) and the
    // one-click Deny; it proposes nothing of its own.
    let timeline = asset("/views/timeline.js");
    let renderer = &timeline[timeline
        .find("// ---- Cards (docs/plans/console-approvals-home.md)")
        .expect("the card renderer")
        ..timeline
            .find("// ---- Actions: the one confirm dialog")
            .unwrap()];
    let named: Vec<String> = renderer
        .match_indices("action: ")
        .flat_map(|(at, _)| {
            let segment = renderer[at + 8..].split([',', '}', '\n']).next().unwrap();
            js_literals(segment).into_iter().map(|(n, _)| n)
        })
        .collect();
    assert_eq!(named, ["approval-deny"], "the renderer's own writes");
    assert!(renderer.contains("cards.approve(r.card"));
    assert!(!renderer.contains("cards.propose("));
    let approve = &shell[shell.find("approve(card, { onDone } = {}) {").unwrap()..];
    let approve = &approve[..approve.find("relink(card)").unwrap()];
    assert!(approve.contains("action: \"card-approve\", id: card.id"));
    // A secret typed into a card stays in the page's memory: never in storage or the URL.
    let cards = &shell[shell
        .find("// ---- Cards (docs/plans/console-approvals-home.md)")
        .unwrap()..];
    let cards = &cards[..cards.find("// ---- Cards in fixture mode").unwrap()];
    for banned in ["localStorage", "sessionStorage", "pushState", "console.log"] {
        assert!(!cards.contains(banned), "cards use {banned}");
    }
    assert!(!renderer.contains("localStorage") && !renderer.contains("sessionStorage"));
    // The fixture Home draws cards in every state from the recorded app_cards answer.
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web/fixtures");
    let list: Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{dir}/timeline_list.json")).unwrap(),
    )
    .unwrap();
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(format!("{dir}/app_cards.json")).unwrap())
            .unwrap();
    let pinned: Vec<&Value> = list["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["card"].is_object())
        .collect();
    for card in recorded.as_array().unwrap() {
        assert!(
            pinned
                .iter()
                .any(|r| r["card"] == *card && r["instance"] == card["space"]),
            "{} is pinned on the fixture Home",
            card["id"]
        );
    }
}

/// Settings and the capability pages only read (docs/plans/console-approvals-home.md, A8): none
/// calls the write path or the confirm dialog; each change is a card proposed through the
/// shell's cards.
#[test]
fn settings_views_make_no_writes() {
    let web = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console/web");
    for file in [
        "views/settings.js",
        "views/options.js",
        "views/capabilities.js",
        "views/access.js",
        "views/data.js",
        "views/platform.js",
    ] {
        let body = std::fs::read_to_string(format!("{web}/{file}")).unwrap();
        for banned in [
            "confirm(",
            "confirm,",
            "write(",
            "/console/write/",
            "pigeonPasskey",
            "\"card-approve\"",
            "sha256",
        ] {
            assert!(!body.contains(banned), "{file} uses {banned}");
        }
    }
    // Site keeps its one-click publish (site-deploy); its visitor changes are cards.
    let site = std::fs::read_to_string(format!("{web}/views/site.js")).unwrap();
    assert_eq!(site.matches("confirm({").count(), 1, "site-deploy alone");
    assert!(site.contains("action: \"site-deploy\""));
    assert_eq!(site.matches("shell.cards.compose({").count(), 2);
}
