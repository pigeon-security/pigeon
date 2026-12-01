//! The settings sheet (docs/plans/console-timeline.md, T10–T15): its reads on `/app/op` and its
//! view in the console's assets.

use pigeon_capabilities::console::areas::{AREA_PLAN, EMAIL_FORWARD_PLAN, SITE_FOOTER};
use pigeon_capabilities::console::ops::{app_read_instance, read_keys};
use pigeon_capabilities::console::page::ASSETS;
use serde_json::json;

/// The sheet's own reads take the instance, whose viewer role they need, and the sheet's view is
/// served with the shell.
#[test]
fn settings_reads_and_view_are_served() {
    for (name, keys) in [
        (AREA_PLAN, &["instance", "area", "on"][..]),
        (EMAIL_FORWARD_PLAN, &["instance", "changes"][..]),
        (SITE_FOOTER, &["instance"][..]),
    ] {
        assert_eq!(read_keys(name), Some(keys), "{name}");
        let args = json!({ "instance": "docs" });
        assert_eq!(app_read_instance(name, &args), Some(Some("docs")), "{name}");
    }
    assert!(
        ASSETS
            .iter()
            .any(|(path, ..)| *path == "/app/views/settings.js")
    );
}
