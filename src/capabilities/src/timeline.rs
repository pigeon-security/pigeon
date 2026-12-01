//! The console's timeline (docs/plans/console-timeline.md): `timeline_list`, one newest-first,
//! paged list of everything pigeon did for the person across Sites, Data, Platform and
//! Approvals, threads folded; and `timeline_summary`, the activity and cost a range shows. Both
//! are read-only, ask membership themselves ([`crate::membership::OWN_TOOLS`]) and are served
//! by the console capability. Phase 0: registered, not built.

use pigeon_core::mcp::Tool;
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::Context;

/// The list's tool name.
pub const LIST: &str = "timeline_list";
/// The summary's tool name.
pub const SUMMARY: &str = "timeline_summary";

/// The groups a row belongs to (T2).
pub const GROUPS: &[&str] = &["sites", "data", "platform", "appr"];
/// The ranges the summary takes (T5).
pub const RANGES: &[&str] = &["1d", "7d", "31d", "all"];

/// The two tools, as the console capability registers them.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: LIST,
            description: "The person's timeline, newest first: site releases, ingest runs, \
                          landings with their CI jobs, agent runs and decided approvals, each \
                          thread folded into one row, with what waits for them pinned when no \
                          cursor is given. Every space they are a member of, or one. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "instance": { "type": "string", "description": "One space's id; every space the person is a member of when absent." },
                    "from_ms": { "type": "integer", "description": "The range's start, in ms since the epoch." },
                    "to_ms": { "type": "integer", "description": "The range's end, in ms since the epoch." },
                    "groups": {
                        "type": "array",
                        "items": { "type": "string", "enum": GROUPS },
                        "description": "Only these groups; every group when absent."
                    },
                    "q": { "type": "string", "description": "Only rows whose text contains this." },
                    "cursor": { "type": "string", "description": "The previous page's `cursor`." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Rows per page; 50 when absent." }
                },
                "required": ["from_ms", "to_ms"]
            }),
        },
        Tool {
            name: SUMMARY,
            description: "The timeline's summary over a range: per group, its count and the \
                          spans and events the activity chart draws; daily cost by Sites, Data \
                          and Platform. Every space the person is a member of, or one. \
                          Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "instance": { "type": "string", "description": "One space's id; every space the person is a member of when absent." },
                    "range": { "type": "string", "enum": RANGES, "description": "The range, ending now." }
                },
                "required": ["range"]
            }),
        },
    ]
}

/// Runs `tool`, one of [`tools`].
pub async fn call(_cx: &Context<'_>, tool: &str, _args: &Value) -> Result<Value> {
    match tool {
        LIST | SUMMARY => Err(Error::RustError(format!("{tool} is not built yet"))),
        other => Err(crate::unknown(other)),
    }
}
