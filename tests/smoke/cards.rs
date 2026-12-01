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
