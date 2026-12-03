//! Approval cards (docs/plans/console-approvals-home.md): the contract the server, the console and
//! the fixtures share.

use pigeon_capabilities::cards::{self, View};
use serde_json::Value;

/// The recorded `app_cards` answer the console's fixture mode draws is a list of [`View`]s, and
/// covers every state the card renderer draws.
#[test]
fn cards_fixture_matches_the_contract() {
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/console/web/fixtures/app_cards.json"
    );
    let body = std::fs::read_to_string(file).unwrap();
    let views: Vec<View> = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{file}: {e}"));
    assert!(!views.is_empty());
    let states: Vec<Value> = views
        .iter()
        .map(|v| serde_json::to_value(v.state).unwrap())
        .collect();
    for want in ["draft", "failed", "waiting", "ready", "done"] {
        assert!(states.iter().any(|s| s == want), "no card in state {want}");
    }
    for v in &views {
        assert_eq!(v.label, v.kind.label(), "{}", v.id);
        for w in &v.writes {
            // A secret never crosses: only its digest.
            assert!(
                w.change.get("value").is_none(),
                "{}: a secret value in a write",
                v.id
            );
        }
        for i in &v.inputs {
            assert!(
                i.write < v.writes.len(),
                "{}: input for a write it does not have",
                v.id
            );
            if i.kind == "secret" {
                assert!(i.value.is_null(), "{}: a secret's value in an input", v.id);
            }
        }
    }
}

/// The probe default turns `write_check`'s answer into checks: an error or `{errors}` fails,
/// anything else passes.
#[test]
fn cards_probe_default_maps_write_check() {
    let ok = cards::probe_default(Ok(Value::Null));
    assert_eq!(ok["checks"][0]["status"], "ok");
    let errors = cards::probe_default(Ok(
        serde_json::json!({ "errors": [{ "message": "tools: pick at least one" }] }),
    ));
    assert_eq!(errors["checks"][0]["status"], "fail");
    assert_eq!(errors["checks"][0]["text"], "tools: pick at least one");
    let err = cards::probe_default(Err(worker::Error::RustError("refused".into())));
    assert_eq!(err["checks"][0]["status"], "fail");
}

// ---- The card's life, through its pure rules and the core approval steps ----

use pigeon_capabilities::cards::{
    Asked, Check, Kind, Payload, State, Status, Who, approved_changes, approver_refusal, digest,
    payload_of, probed, proposal, replace_writes, space_problems, state, view_of, views,
    writes_digest,
};
use pigeon_capabilities::console::write::{self as console_write, Step};
use pigeon_capabilities::membership::{Access, Role};
use pigeon_core::approval::{self, Kind as ApprovalKind, Record, State as Stage};
use serde_json::json;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 60 * 60 * 1000;

/// A person's access: `admin`, and their roles. The platform has a home and three spaces.
fn access(person: &str, roles: &[(&str, Role)]) -> Access {
    Access {
        person: person.into(),
        admin: false,
        roles: roles.iter().map(|(i, r)| (i.to_string(), *r)).collect(),
        home: Some("pigeon.dev".into()),
        instances: ["pigeon.dev", "sandbox", "incumbent-a"]
            .map(str::to_string)
            .to_vec(),
    }
}

fn asked(by: &str) -> Asked {
    Asked {
        by: by.into(),
        via: "settings".into(),
        from: None,
    }
}

/// Card `p` as the Directory keeps it, proposed by `caller` at `at`.
fn record(id: &str, p: &Payload, caller: &str, at: i64) -> Record {
    approval::new(
        id.into(),
        ApprovalKind::Other(cards::KIND.into()),
        p.space.clone(),
        digest(p),
        json!({ "instance": p.space, "title": p.title, "request": cards::key(&p.space, &p.writes) }),
        serde_json::to_value(p).unwrap(),
        caller.into(),
        None,
        at,
    )
}

/// `r` approved by Person A, its digest as it was read.
fn approved(r: &mut Record) {
    let digest = r.digest.clone();
    approval::decide(r, true, &digest, "person-a", NOW).unwrap();
}

/// `r` with its payload replaced by `p`, as `approval.card_update` keeps it.
fn kept(mut r: Record, p: &Payload) -> Record {
    assert_eq!(cards::update_refusal(&r, &r.digest.clone()), None);
    r.payload = serde_json::to_value(p).unwrap();
    r.digest = digest(p);
    r
}

/// What `/console/card/check` keeps for `p`, with `secret` the value typed for each secret
/// write and `answers` each write's `write_probe` answer: each change bound (a secret by its
/// digest only), the checks, and `checked`.
fn checked(p: &mut Payload, secret: &str, answers: &[Value]) {
    let mut seen = Vec::new();
    let mut checks = Vec::new();
    for (w, answer) in p.writes.iter_mut().zip(answers) {
        let a = console_write::action(&w.action).unwrap();
        let raw = if a.change == console_write::Change::Secret {
            json!({ "value": secret })
        } else {
            w.change.clone()
        };
        let change = a.change(&raw, Step::Finish).unwrap();
        w.change = if a.change == console_write::Change::Secret {
            json!({ "digest": console_write::secret_digest(&change) })
        } else {
            change
        };
        checks.extend(probed(Ok(answer.clone()), &mut seen));
    }
    p.checked = Some(writes_digest(&p.writes));
    p.checks = Some(checks);
}

fn ok_probe() -> Value {
    json!({ "checks": [{ "id": "format", "label": "Format", "status": "ok", "text": "It reads as a key." }] })
}

/// A card is proposed as a draft, fails a probe, passes once fixed, and its passkey binds its
/// digest: a write changed after its check, a wrong secret or a changed card is refused. The
/// writes are made in order and the outcome keeps no secret and no revealed value.
#[test]
fn cards_propose_check_approve_and_make() {
    let owner = access("person-a", &[("sandbox", Role::Owner)]);
    let operator = access("kai", &[("sandbox", Role::Operator)]);
    let viewer = access("sam", &[("sandbox", Role::Viewer)]);
    let stranger = access("ash", &[("incumbent-a", Role::Owner)]);
    let secret = "r2-key-0123456789";

    // Propose: two writes of one intent (A5), the secret's value never in the proposal.
    let body = json!({
        "space": "sandbox",
        "why": "Large files need their own key.",
        "writes": [
            { "action": "data-multipart-key-set", "target": "sandbox" },
            { "action": "instance-put", "target": "sandbox", "change": { "record": "name = \"sandbox\"\n" } },
        ],
    });
    let mut p = proposal(&body, asked("Kai")).unwrap();
    assert_eq!(p.kind, Kind::Credential, "the first write's kind");
    assert_eq!(p.who, Who::Owner);
    assert_eq!(
        p.steps,
        [
            "Check and store an R2 key for large-file uploads",
            "Save an instance record"
        ]
    );
    assert!(
        p.title.starts_with("Check and store an R2 key"),
        "{}",
        p.title
    );
    assert!(p.writes[0].change.is_null() && p.checks.is_none());
    assert_eq!(
        space_problems(&operator, &p.space, &p.writes),
        Vec::<String>::new()
    );
    for (bad, why) in [
        (
            json!({ "space": "sandbox", "writes": [{ "action": "data-multipart-key-set", "target": "sandbox", "change": { "value": secret } }] }),
            "never kept before approval",
        ),
        (
            json!({ "space": "sandbox", "writes": [{ "action": "run-stop", "target": "r1" }] }),
            "one-click",
        ),
        (
            json!({ "space": "sandbox", "writes": [{ "action": "card-approve", "target": "c1" }] }),
            "one-click",
        ),
        (
            json!({ "space": "sandbox", "writes": [{ "action": "nope", "target": "x" }] }),
            "no change `nope`",
        ),
        (json!({ "space": "sandbox", "writes": [] }), "1 to 8"),
        (
            json!({ "space": "sandbox", "writes": [{ "action": "instance-put", "target": "sandbox" }], "extra": 1 }),
            "no field `extra`",
        ),
        (
            json!({ "space": "sandbox", "kind": "nope", "writes": [{ "action": "instance-put", "target": "sandbox" }] }),
            "`kind` is",
        ),
    ] {
        let refused = proposal(&bad, asked("Kai")).unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
    // A write about another space goes on a card of its own.
    let elsewhere = proposal(
        &json!({ "space": "sandbox", "writes": [{ "action": "instance-put", "target": "incumbent-a" }] }),
        asked("Kai"),
    )
    .unwrap();
    let problems = space_problems(&operator, "sandbox", &elsewhere.writes);
    assert!(problems[0].contains("about incumbent-a"), "{problems:?}");

    // Stored, it is a draft: its secret waits for the person.
    let r = record("card1", &p, "kai", NOW);
    assert_eq!(
        r.expires_ms - r.created_ms,
        7 * 24 * HOUR,
        "a card lives 7 days"
    );
    assert_eq!(payload_of(&r).unwrap(), p);
    let v = view_of(&r, &[], &operator, NOW).unwrap();
    assert_eq!(v.state, State::Draft);
    assert_eq!(v.label, "Credential");
    assert_eq!(
        v.writes[0].title,
        "Check and store an R2 key for large-file uploads"
    );
    assert_eq!(v.inputs.len(), 1);
    assert_eq!(
        (
            v.inputs[0].write,
            v.inputs[0].kind.as_str(),
            v.inputs[0].path.as_str()
        ),
        (0, "secret", "value")
    );
    assert!(v.inputs[0].value.is_null() && !v.may_approve);
    assert!(view_of(&r, &[], &stranger, NOW).is_none(), "not a member");

    // Checked with a failing probe: failed, the provider's code kept verbatim (A3).
    checked(
        &mut p,
        secret,
        &[
            json!({ "checks": [
                { "id": "format", "label": "Format", "status": "ok", "text": "It reads as a key." },
                { "id": "write", "label": "Write a test object", "status": "fail", "text": "R2 refused the key.", "code": "403 · \"AccessDenied\"" },
            ] }),
            json!({ "checks": [{ "id": "format", "label": "Record", "status": "ok", "text": "The record parses." }] }),
        ],
    );
    let r = kept(r, &p);
    let v = view_of(&r, &[], &owner, NOW).unwrap();
    assert_eq!(v.state, State::Failed);
    let checks = v.checks.clone().unwrap();
    assert_eq!(checks[1].code.as_deref(), Some("403 · \"AccessDenied\""));
    assert_eq!(checks[2].id, "format-2", "ids are unique within the card");
    // Only the digest of the secret is kept, and read.
    let stored = serde_json::to_string(&r).unwrap();
    assert!(!stored.contains(secret), "a secret at rest");
    assert_eq!(
        v.writes[0].change,
        json!({ "digest": pigeon_core::oauth::hash(secret) })
    );
    assert!(!serde_json::to_string(&v).unwrap().contains(secret));

    // Fixed and checked again: ready, and only an owner may approve a credential card.
    checked(&mut p, secret, &[ok_probe(), ok_probe()]);
    let r = kept(r, &p);
    assert_eq!(view_of(&r, &[], &owner, NOW).unwrap().state, State::Ready);
    assert!(view_of(&r, &[], &owner, NOW).unwrap().may_approve);
    assert!(!view_of(&r, &[], &operator, NOW).unwrap().may_approve);
    assert!(!view_of(&r, &[], &viewer, NOW).unwrap().may_approve);

    // The record's digest covers the writes and the checks (A4); `checked` the writes only.
    let mut other_checks = p.clone();
    other_checks.checks = Some(vec![Check::new("x", "X", Status::Ok, "fine")]);
    assert_ne!(digest(&other_checks), digest(&p));
    assert_eq!(
        writes_digest(&other_checks.writes),
        writes_digest(&p.writes)
    );

    // A write changed after its check makes it a draft again, by update or in place.
    let mut changed = p.clone();
    changed.writes[1].change = json!({ "record": "name = \"other\"\n" });
    assert_eq!(state(&r, &changed, &|_| true, NOW), State::Draft);
    let mut updated = p.clone();
    replace_writes(&mut updated, p.writes.clone());
    assert!(updated.checks.is_none());
    assert_eq!(state(&r, &updated, &|_| true, NOW), State::Draft);

    // Approve: the passkey is bound to the card's digest; the secret is sent again and must be
    // the one checked. At `begin` only its digest crosses, bound the same as the value.
    let approve = console_write::action(cards::APPROVE).unwrap();
    assert_eq!(approve.policy, console_write::Policy::Approval);
    assert!(
        approve.card.is_none(),
        "the passkey step is not itself a card"
    );
    let at_begin = approve
        .change(
            &json!({ "values": { "0": { "digest": pigeon_core::oauth::hash(secret) } } }),
            Step::Begin,
        )
        .unwrap();
    let at_finish = approve
        .change(
            &json!({ "values": { "0": { "value": secret } } }),
            Step::Finish,
        )
        .unwrap();
    assert_eq!(approve.bound(&at_begin), approve.bound(&at_finish));
    assert!(
        approve
            .change(
                &json!({ "values": { "0": { "digest": pigeon_core::oauth::hash(secret) } } }),
                Step::Finish
            )
            .is_err(),
        "the value itself at finish"
    );
    assert!(
        approve
            .change(
                &json!({ "values": { "x": { "value": "v" } } }),
                Step::Finish
            )
            .is_err()
    );
    let bound_to = |r: &Record| {
        console_write::digest(
            approve,
            "person-a",
            &json!(r.id),
            &approve.bound(&at_finish),
            Some(&approval::purpose(&r.id, &r.digest)),
        )
    };
    let before = bound_to(&r);
    let mut rechecked = p.clone();
    checked(
        &mut rechecked,
        secret,
        &[
            ok_probe(),
            json!({ "checks": [{ "id": "f", "label": "F", "status": "warn", "text": "Old." }] }),
        ],
    );
    assert_ne!(
        before,
        bound_to(&kept(r.clone(), &rechecked)),
        "a passkey for the card as it was"
    );

    let changes = approved_changes(&p, &at_finish["values"]).unwrap();
    assert_eq!(changes[0], json!({ "value": secret }));
    assert_eq!(changes[1], p.writes[1].change);
    assert_eq!(
        approved_changes(&p, &at_begin["values"]).unwrap()[1],
        p.writes[1].change
    );
    let wrong = approved_changes(&p, &json!({ "0": { "value": "another-key-000" } })).unwrap_err();
    assert!(
        wrong.contains("not the one this card was checked with"),
        "{wrong}"
    );
    let missing = approved_changes(&p, &json!({})).unwrap_err();
    assert!(missing.contains("Type the value for write 1"), "{missing}");
    let extra = approved_changes(
        &p,
        &json!({ "0": { "value": secret }, "1": { "value": "x" } }),
    )
    .unwrap_err();
    assert!(extra.contains("takes no value"), "{extra}");

    // Who approves (A10).
    assert_eq!(approver_refusal("sandbox", p.who, Some(Role::Owner)), None);
    let refused = approver_refusal("sandbox", p.who, Some(Role::Operator)).unwrap();
    assert!(refused.contains("Only an owner of sandbox"), "{refused}");

    // Decided, claimed and made: applying, then done; the outcome keeps each write's message,
    // never the secret or a revealed value.
    let mut r = r;
    approved(&mut r);
    assert_eq!(
        view_of(&r, &[], &owner, NOW).unwrap().state,
        State::Applying
    );
    approval::claim(&mut r, cards::RUN, NOW).unwrap();
    assert_eq!(
        view_of(&r, &[], &owner, NOW).unwrap().state,
        State::Applying
    );
    assert!(
        cards::update_refusal(&r, &r.digest.clone())
            .unwrap()
            .contains("approved"),
        "an approved card no longer changes"
    );
    let made = vec![
        json!({ "message": "The key is stored.", "reveal": { "value": "tok-shown-once", "kind": "token" } }),
        json!({ "message": "sandbox is saved." }),
    ];
    let titles = ["Check and store an R2 key", "Save an instance record"];
    let summary = cards::apply_summary(&titles, &made, None);
    assert_eq!(
        summary,
        "Check and store an R2 key: The key is stored. Save an instance record: sandbox is saved."
    );
    let answer = cards::kept_answer(&["data-multipart-key-set", "instance-put"], &made);
    assert!(approval::finish(
        &mut r,
        Ok(&answer),
        Some(summary),
        None,
        NOW + 1
    ));
    let v = view_of(&r, &[], &owner, NOW + 2).unwrap();
    assert_eq!(v.state, State::Done);
    assert_eq!(v.outcome["status"], "done");
    let kept_text = serde_json::to_string(&r).unwrap();
    for never in [secret, "tok-shown-once"] {
        assert!(!kept_text.contains(never), "{never} in the outcome");
    }
    assert_eq!(
        r.outcome.as_ref().unwrap().result["writes"][1]["action"],
        "instance-put"
    );

    // Stopped at the first failure: broken, saying how far it got.
    let half = cards::apply_summary(&titles, &made[..1], Some("the record changed"));
    assert!(
        half.contains("Save an instance record failed: the record changed"),
        "{half}"
    );
    assert!(half.contains("1 of 2 writes were made"), "{half}");
    let mut broken = record("card2", &p, "kai", NOW);
    approved(&mut broken);
    approval::claim(&mut broken, cards::RUN, NOW).unwrap();
    approval::finish(
        &mut broken,
        Err("the record changed"),
        Some(half),
        None,
        NOW,
    );
    assert_eq!(
        view_of(&broken, &[], &owner, NOW).unwrap().state,
        State::Broken
    );

    // Discarded or denied, and expired.
    let mut denied = record("card3", &p, "kai", NOW);
    approval::decide(&mut denied, false, "", "person-a", NOW).unwrap();
    assert_eq!(
        view_of(&denied, &[], &owner, NOW).unwrap().state,
        State::Denied
    );
    let old = record("card4", &p, "kai", NOW - 8 * 24 * HOUR);
    assert_eq!(
        view_of(&old, &[], &owner, NOW).unwrap().state,
        State::Expired
    );
}

/// Each console write is a card action of the plan's kind, or one of A7's one-click actions;
/// who approves follows the kind (A10), and a proposer's kind never lowers it.
#[test]
fn cards_actions_kinds_and_who_approves() {
    let one_click = [
        "run-stop",
        "run-note",
        "run-extend",
        "land-cancel",
        "site-rollback",
        "site-deploy",
        "digitalocean-droplet-start",
        "digitalocean-droplet-cancel",
        "approval-approve",
        "approval-deny",
        "land-approve",
        // Revoking a delegation (docs/plans/approval-delegation.md): only ever takes away.
        "grant-revoke",
        cards::APPROVE,
    ];
    for a in console_write::ACTIONS {
        assert_eq!(
            a.card.is_none(),
            one_click.contains(&a.id),
            "{}: card or one-click",
            a.id
        );
    }
    let kind = |id: &str| console_write::action(id).unwrap().card.unwrap();
    for (id, want) in [
        ("secret-set", Kind::Credential),
        ("data-ingest-connection-key-set", Kind::Credential),
        ("digitalocean-token-set", Kind::Credential),
        ("instance-put", Kind::Record),
        ("linked-unlink", Kind::Link),
        ("linked-relink", Kind::Link),
        ("data-ingest-plan", Kind::Ingest),
        ("token-issue", Kind::Access),
        ("invite", Kind::Access),
        ("passkey-remove", Kind::Access),
        ("app-disconnect", Kind::Access),
        ("member-set", Kind::Access),
        ("model-defaults", Kind::Setting),
        ("agents-config", Kind::Setting),
        ("land-approval", Kind::Setting),
        ("apple-adopt", Kind::Setting),
    ] {
        if console_write::action(id).is_some() {
            assert_eq!(kind(id), want, "{id}");
        }
    }
    let relink = console_write::action("linked-relink").unwrap();
    assert_eq!(relink.title, "Relink a Cloudflare account");
    assert_eq!(relink.handler, console_write::Handler::Capability("linked"));
    assert_eq!(relink.target, console_write::Target::Instance);
    assert_eq!(relink.change, console_write::Change::Nothing);
    for id in [
        pigeon_capabilities::instances::tenancy::ADMIT,
        "shared-sites-convert",
    ] {
        assert_eq!(kind(id), Kind::Plan, "{id}");
    }

    // An ingest plan: an operator approves it, a viewer never.
    let plan = proposal(
        &json!({ "space": "sandbox", "writes": [{ "action": "data-ingest-plan", "target": "sandbox",
            "change": { "continue": "ingest-20261201-abcdef", "connection": "b2-main" } }] }),
        asked("Kai"),
    );
    let plan = match plan {
        Ok(p) => p,
        Err(why) => panic!("{why}"),
    };
    assert_eq!((plan.kind, plan.who), (Kind::Ingest, Who::Operator));
    assert_eq!(
        approver_refusal("sandbox", plan.who, Some(Role::Operator)),
        None
    );
    assert!(approver_refusal("sandbox", plan.who, Some(Role::Viewer)).is_some());
    assert!(approver_refusal("sandbox", plan.who, None).is_some());
    // Named a plan by its proposer, a credential write is still an owner's to approve.
    let mixed = proposal(
        &json!({ "space": "sandbox", "kind": "ingest", "writes": [{ "action": "data-multipart-key-set", "target": "sandbox" }] }),
        asked("Kai"),
    )
    .unwrap();
    assert_eq!((mixed.kind, mixed.who), (Kind::Ingest, Who::Owner));
    // A tool write's inputs: none where the change is not one obvious value.
    assert!(cards::inputs(&plan.writes).is_empty());
    let token = proposal(
        &json!({ "space": "pigeon.dev", "writes": [{ "action": "token-issue", "target": "ci", "change": { "days": 30 } }] }),
        asked("Person A"),
    )
    .unwrap();
    let inputs = cards::inputs(&token.writes);
    assert_eq!(
        (inputs[0].kind.as_str(), inputs[0].path.as_str()),
        ("number", "days")
    );
    assert_eq!(inputs[0].value, json!(30));
}

/// A card waits for the cards it names; reads show the open ones and those ended within a day,
/// to viewers and above on their space, newest first.
#[test]
fn cards_wait_and_read() {
    let owner = access("person-a", &[("sandbox", Role::Owner)]);
    let viewer = access("sam", &[("sandbox", Role::Viewer)]);
    let stranger = access("ash", &[("incumbent-a", Role::Owner)]);
    let write = json!([{ "action": "linked-unlink", "target": "sandbox" }]);
    let mut first = proposal(
        &json!({ "space": "sandbox", "writes": write }),
        asked("Person A"),
    )
    .unwrap();
    checked(&mut first, "", &[ok_probe()]);
    let a = record("cardA", &first, "person-a", NOW);
    let mut second = proposal(
        &json!({ "space": "sandbox", "waits": ["cardA"], "writes": [{ "action": "linked-relink", "target": "sandbox" }] }),
        asked("Person A"),
    )
    .unwrap();
    assert_eq!(second.kind, Kind::Link);
    checked(&mut second, "", &[ok_probe()]);
    let b = record("cardB", &second, "person-a", NOW + 1);

    let v = view_of(&b, std::slice::from_ref(&a), &owner, NOW).unwrap();
    assert_eq!(v.state, State::Waiting);
    assert!(!v.may_approve);
    assert_eq!(
        (v.waits[0].id.as_str(), v.waits[0].state),
        ("cardA", State::Ready)
    );
    assert_eq!(v.waits[0].title, first.title);
    let gone = view_of(&b, &[], &owner, NOW).unwrap();
    assert_eq!(gone.waits[0].state, State::Expired);
    assert_eq!(gone.state, State::Waiting);

    let mut done = a.clone();
    approved(&mut done);
    approval::claim(&mut done, cards::RUN, NOW).unwrap();
    approval::finish(
        &mut done,
        Ok(&json!({})),
        Some("Unlinked.".into()),
        None,
        NOW,
    );
    let v = view_of(&b, std::slice::from_ref(&done), &owner, NOW).unwrap();
    assert_eq!(v.state, State::Ready);
    assert!(v.may_approve);
    // A pending check (the person has not come back from Cloudflare) keeps it a draft.
    let mut pending = second.clone();
    pending.checks = Some(vec![Check::new(
        "pending",
        "Waiting for Cloudflare",
        Status::Pending,
        "Continue at Cloudflare.",
    )]);
    assert_eq!(state(&b, &pending, &|_| true, NOW), State::Draft);

    // Reads: newest first; ended within a day shown, older not; viewers see, strangers don't.
    let mut old = done.clone();
    old.id = "cardOld".into();
    let later = NOW + 2 * 24 * HOUR;
    let cards_now = [done.clone(), b.clone()];
    let seen = views(&cards_now, &[], &viewer, NOW + HOUR);
    assert_eq!(
        seen.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(),
        ["cardB", "cardA"]
    );
    assert!(seen.iter().all(|v| !v.may_approve));
    assert!(views(&cards_now, &[], &stranger, NOW).is_empty());
    let after = views(&[old], &[], &owner, later);
    assert!(after.is_empty(), "ended over a day ago");
}

/// The Directory's rules for cards: a proposal already open is answered instead, whoever asked;
/// a person may hold many open cards, not unboundedly many; a stale update is refused. Its
/// queries run on its real schema.
#[test]
fn cards_directory_rules_and_queries() {
    use pigeon_capabilities::users::MIGRATIONS;

    let p = proposal(
        &json!({ "space": "sandbox", "writes": [{ "action": "linked-unlink", "target": "sandbox" }] }),
        asked("Kai"),
    )
    .unwrap();
    let key = cards::key(&p.space, &p.writes);
    let open = record("c1", &p, "kai", NOW);
    let found = cards::open_for(std::slice::from_ref(&open), Some(&key), "person-a").unwrap();
    assert_eq!(
        found.map(|r| r.id.as_str()),
        Some("c1"),
        "Change… twice opens one card"
    );
    // The key is the space and the writes' actions and targets, not their changes.
    let mut other_change = p.clone();
    other_change.writes[0].change = json!({});
    assert_eq!(cards::key(&p.space, &other_change.writes), key);
    let other = proposal(
        &json!({ "space": "sandbox", "writes": [{ "action": "linked-relink", "target": "sandbox" }] }),
        asked("Kai"),
    )
    .unwrap();
    let other_key = cards::key(&other.space, &other.writes);
    assert_ne!(other_key, key);
    // More than the five a caller may hold of other approvals; fifty is the most.
    let many: Vec<Record> = (0..cards::MAX_OPEN_PER_CALLER)
        .map(|i| {
            let mut r = record(&format!("m{i}"), &p, "kai", NOW);
            r.summary[cards::REQUEST] = json!(format!("k{i}"));
            r
        })
        .collect();
    assert!(
        cards::open_for(&many[..6], Some(&other_key), "kai")
            .unwrap()
            .is_none()
    );
    let full = cards::open_for(&many, Some(&other_key), "kai").unwrap_err();
    assert!(full.contains("discard or decide one"), "{full}");
    assert!(
        cards::open_for(&many, Some(&other_key), "person-a")
            .unwrap()
            .is_none()
    );
    // Ended cards and other approvals are not open cards.
    let mut ended = open.clone();
    ended.state = Stage::Denied;
    assert!(
        cards::open_for(&[ended], Some(&key), "kai")
            .unwrap()
            .is_none()
    );

    // An update holds only for the card as it was read, while it is pending.
    assert_eq!(cards::update_refusal(&open, &open.digest), None);
    assert!(
        cards::update_refusal(&open, "older")
            .unwrap()
            .contains("changed meanwhile")
    );
    let mut tool = open.clone();
    tool.kind = ApprovalKind::ToolCall;
    assert!(
        cards::update_refusal(&tool, &tool.digest)
            .unwrap()
            .contains("not a card")
    );

    // The queries, on the Directory's schema.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for m in MIGRATIONS {
        db.execute_batch(m).unwrap();
    }
    let put = |r: &Record| {
        db.execute(
            "INSERT OR REPLACE INTO approvals (id, caller_id, digest, state, expires_ms, record) VALUES (?, ?, ?, ?, ?, ?)",
            rusqlite::params![r.id, r.caller_id, r.digest, r.state.name(), r.expires_ms, serde_json::to_string(r).unwrap()],
        )
        .unwrap();
    };
    put(&open);
    let mut decided = record("c2", &p, "kai", NOW - 30 * 24 * HOUR);
    decided.state = Stage::Denied;
    decided.decided_ms = Some(NOW - 2 * HOUR);
    put(&decided);
    let mut long_ago = record("c3", &p, "kai", NOW - 30 * 24 * HOUR);
    long_ago.state = Stage::Expired;
    put(&long_ago);
    let mut call = record("t1", &p, "kai", NOW);
    call.kind = ApprovalKind::ToolCall;
    put(&call);
    let ids = |sql: &str, args: Vec<i64>| -> Vec<String> {
        let mut q = db.prepare(sql).unwrap();
        let mut out: Vec<String> = q
            .query_map(rusqlite::params_from_iter(args), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .map(|r| serde_json::from_str::<Record>(&r.unwrap()).unwrap().id)
            .collect();
        out.sort();
        out
    };
    let since = NOW - cards::ENDED_SHOWN_MS;
    assert_eq!(ids(cards::CARDS_SQL, vec![since, since]), ["c1", "c2"]);
    assert_eq!(ids(cards::OPEN_CARDS_SQL, vec![]), ["c1"]);
}

/// The routes: the card steps take a session or the app's bearer; a card action's old `begin`
/// and `finish` answer 410 to the web and keep working by bearer; one-click actions and the
/// approval decisions are unaffected.
#[test]
fn cards_routes_and_the_old_write_path() {
    use pigeon_capabilities::console::{CardStep, Post};

    for (path, step) in [
        ("/console/card/propose", CardStep::Propose),
        ("/console/card/update", CardStep::Update),
        ("/console/card/check", CardStep::Check),
        ("/console/card/discard", CardStep::Discard),
    ] {
        let post = Post::route(path).unwrap();
        assert_eq!(post, Post::Card(step), "{path}");
        assert!(post.takes_bearer(), "{path}");
    }
    assert!(
        Post::route("/console/card/approve").is_none(),
        "approve is a write"
    );
    assert_eq!(
        Post::route("/console/write/card-approve/finish"),
        Some(Post::Write)
    );

    let gone = |id: &str, bearer: bool| {
        console_write::gone_for_web(console_write::action(id).unwrap(), bearer)
    };
    let web = gone("data-ingest-connection-key-set", false).unwrap();
    assert!(web.contains("made through a card on Home"), "{web}");
    assert!(!web.contains("  "), "{web}");
    assert_eq!(
        gone("data-ingest-connection-key-set", true),
        None,
        "the app's bearer"
    );
    assert_eq!(gone("secret-set", true), None);
    for one_click in [
        "run-stop",
        "site-deploy",
        "approval-approve",
        "approval-deny",
        "land-approve",
        cards::APPROVE,
    ] {
        assert_eq!(gone(one_click, false), None, "{one_click}");
    }
}

/// The reads: `app_cards` is on the console's allowlist, read by each card's own space; the
/// timeline pins open cards with the card on the row and no generic approve; `approvals_list`
/// lists cards apart; the Approver runs none (A11); `card_propose` makes an agent's draft.
#[test]
fn cards_reads_timeline_and_card_propose() {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::console::ops::{READS, allowed, app_read_instance};

    assert!(
        READS
            .iter()
            .any(|(op, keys)| *op == "app_cards" && *keys == ["space"])
    );
    assert!(allowed("app_cards", &json!({ "space": "sandbox" })));
    assert!(!allowed("app_cards", &json!({ "instance": "sandbox" })));
    assert_eq!(
        app_read_instance("app_cards", &json!({ "space": "sandbox" })),
        None
    );

    let owner = access("person-a", &[("sandbox", Role::Owner)]);
    let mut p = proposal(
        &json!({ "space": "sandbox", "writes": [{ "action": "linked-unlink", "target": "sandbox" }] }),
        asked("Person A"),
    )
    .unwrap();
    checked(&mut p, "", &[ok_probe()]);
    let open = record("c1", &p, "person-a", NOW);
    let mut done = record("c2", &p, "person-a", NOW - 1);
    approved(&mut done);
    approval::claim(&mut done, cards::RUN, NOW).unwrap();
    approval::finish(
        &mut done,
        Ok(&json!({})),
        Some("Unlinked.".into()),
        None,
        NOW,
    );
    let seen = views(&[open.clone(), done.clone()], &[], &owner, NOW);
    let rows = pigeon_capabilities::timeline::card_rows(&seen);
    assert_eq!(rows.len(), 1, "only open cards are pinned");
    let row = &rows[0];
    assert!(row.live, "pinned");
    assert_eq!((row.kind, row.instance.as_str()), ("card", "sandbox"));
    assert!(row.actions.is_empty(), "no generic approve or deny");
    assert_eq!(row.card.as_ref().unwrap().id, "c1");
    let shown = serde_json::to_value(row).unwrap();
    assert_eq!(shown["card"]["state"], "ready");
    assert_eq!(shown["state"], "ready");

    // `approvals_list`: a card under `cards`, never under `other`, where approve is offered.
    let listing = pigeon_capabilities::approvals::listing(std::slice::from_ref(&open));
    assert_eq!(listing["cards"][0]["id"], "c1");
    assert_eq!(listing["other"], json!([]));
    // The Approver runs nothing for a card: its writes are made in its approve request.
    assert!(
        pigeon_capabilities::approvals::follow_up(&done)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        pigeon_capabilities::approvals::decided_item(&done)["subject"],
        p.title
    );

    // `card_propose`: registered beside the approvals tools; makes an agent's draft.
    let tools = pigeon_capabilities::approvals::Approvals.tools();
    for name in ["card_propose", "approvals_status", "approvals_list"] {
        assert!(tools.iter().any(|t| t.name == name), "{name}");
    }
    let tool = tools.iter().find(|t| t.name == "card_propose").unwrap();
    assert_eq!(
        tool.input_schema["required"],
        json!(["instance", "action", "target"])
    );
    let args = json!({
        "instance": "sandbox", "action": "data-ingest-connection-key-set",
        "target": { "instance": "sandbox", "name": "b2-main", "version": 3 },
        "why": "The B2 key expired.",
    });
    let p = cards::agent_proposal(&args, "Claude", Some("run-123")).unwrap();
    assert_eq!(
        (p.asked.by.as_str(), p.asked.via.as_str()),
        ("Claude", "agent")
    );
    assert_eq!(p.kind, Kind::Credential);
    let r = record("c9", &p, "agent", NOW);
    assert_eq!(view_of(&r, &[], &owner, NOW).unwrap().state, State::Draft);
    let refused = cards::agent_proposal(
        &json!({ "instance": "sandbox", "action": "data-ingest-connection-key-set",
            "target": { "instance": "sandbox", "name": "b2-main", "version": 3 }, "change": { "value": "k" } }),
        "Claude",
        None,
    )
    .unwrap_err();
    assert!(refused.contains("never kept before approval"), "{refused}");
    assert!(
        cards::agent_proposal(
            &json!({ "instance": "sandbox", "action": "x", "target": "y", "secret": 1 }),
            "Claude",
            None
        )
        .is_err()
    );
}

#[test]
fn historical_inbox_approval_binds_provider_account_and_credential() {
    use pigeon_capabilities::membership::{Need, write_need};
    let action = console_write::MAIL_BACKFILL_START;
    let propose = |target: Value, change: Value| {
        cards::agent_proposal(
            &json!({ "instance": "sandbox", "action": action, "target": target, "change": change }),
            "Codex",
            None,
        )
    };
    let target = json!({ "instance": "sandbox", "account": "user@example.test" });
    let start = console_write::action(action).unwrap();
    let draft = propose(target.clone(), Value::Null).unwrap();
    assert_eq!(draft.who, Who::Owner);
    assert_eq!(
        write_need(start, &draft.writes[0].target),
        Need::On(Some("sandbox".into()), Role::Owner)
    );
    let inputs = cards::inputs(&draft.writes);
    assert_eq!(inputs[0].value, "user@example.test");
    assert_eq!(inputs[1].choices, ["gmail", "icloud", "fastmail", "proton"]);
    assert!(inputs[1].value.is_null(), "the user must choose a provider");
    assert_eq!(inputs[2].path, "target.dry_run");
    assert_eq!(inputs[2].value, false);
    assert!(propose(target.clone(), json!({"value": "mail-password"})).is_err());
    assert!(
        propose(
            json!({"instance": "sandbox", "password": "mail-password"}),
            Value::Null
        )
        .is_err()
    );
    assert!(
        propose(
            json!({"instance": "sandbox", "provider": "other"}),
            Value::Null
        )
        .is_err()
    );
    assert!(
        propose(
            json!({"instance": "sandbox", "provider": "proton", "export_prefix": "mail-exports/../"}),
            Value::Null
        )
        .is_err()
    );

    let mut gmail = propose(
        json!({"instance": "sandbox", "account": "user@example.test", "provider": "gmail"}),
        Value::Null,
    )
    .unwrap();
    let password = "mail-password";
    checked(&mut gmail, password, &[ok_probe()]);
    assert!(!serde_json::to_string(&gmail).unwrap().contains(password));
    let value = json!({"0": {"value": password}});
    assert_eq!(
        approved_changes(&gmail, &value).unwrap(),
        vec![value["0"].clone()]
    );
    assert!(approved_changes(&gmail, &json!({"0": {"value": "another"}})).is_err());
    let digest_at_check = writes_digest(&gmail.writes);
    gmail.writes[0].target["dry_run"] = json!(true);
    assert_ne!(writes_digest(&gmail.writes), digest_at_check);
    gmail.writes[0].target["dry_run"] = json!(false);
    gmail.writes[0].target["provider"] = json!("icloud");
    assert_ne!(writes_digest(&gmail.writes), digest_at_check);

    let mut proton = propose(
        json!({"instance": "sandbox", "account": "user@example.test", "provider": "proton", "export_prefix": "mail-exports/example/"}),
        Value::Null,
    )
    .unwrap();
    assert!(!cards::needs_secret(start, &proton.writes[0].target));
    proton.writes[0].change = json!({});
    assert_eq!(
        approved_changes(&proton, &Value::Null).unwrap(),
        vec![json!({})]
    );
    assert!(approved_changes(&proton, &value).is_err());
}
