//! Instance-local browse requests signed between Core and the chosen Data Worker.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PATH: &str = "/data/browse";
pub const MAX_REQUEST: usize = 16 * 1024;
pub const MAX_RESPONSE: usize = 640 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Tree,
    Stats,
    File,
    RunEntries,
}

impl Op {
    pub const ALL: [Self; 4] = [Self::Tree, Self::Stats, Self::File, Self::RunEntries];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Tree => "data_browse_tree",
            Self::Stats => "data_browse_stats",
            Self::File => "data_browse_file",
            Self::RunEntries => "data_browse_run_entries",
        }
    }

    pub const fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Tree => &["account", "bucket", "parent", "cursor", "limit"],
            Self::Stats => &["account", "bucket", "parent"],
            Self::File => &["sha256", "sighting", "view", "cursor", "limit"],
            Self::RunEntries => &["run", "cursor", "limit", "verdict", "reason", "replay"],
        }
    }

    pub fn accepts(self, arguments: &Value) -> bool {
        arguments.as_object().is_some_and(|arguments| {
            arguments
                .keys()
                .all(|key| self.fields().contains(&key.as_str()))
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub instance: String,
    pub op: Op,
    pub arguments: Value,
}

impl Request {
    pub fn valid_for(&self, instance: &str) -> bool {
        !instance.is_empty() && self.instance == instance && self.op.accepts(&self.arguments)
    }
}

pub fn sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
