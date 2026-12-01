//! The console timeline (docs/plans/console-timeline.md): `timeline_list` and
//! `timeline_summary`, their registration, their place on `/app/op` and their fixtures.

use pigeon_capabilities::console::ops::{allowed, read_keys};
use pigeon_capabilities::membership::OWN_TOOLS;
use pigeon_capabilities::timeline::{self, LIST, SUMMARY};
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
