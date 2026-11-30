//! Typed operations supported by an instance-owned DigitalOcean compute broker.

use serde::{Deserialize, Serialize};

use crate::compute::is_digitalocean_team_id;

pub const PATH: &str = "/ingest/digitalocean/compute";

/// Names one immutable secret generation without carrying the provider token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub team: String,
    pub generation: String,
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Pin {
    pub fn binding(&self, instance: &str) -> Option<String> {
        if !is_digitalocean_team_id(&self.team) || !lower_hex(&self.generation, 24) {
            return None;
        }
        let identity = format!("{instance}:{}", self.team);
        let scope =
            pigeon_core::sign::hmac_sha256(b"pigeon-do-compute-binding-v1", identity.as_bytes());
        let slot = pigeon_core::sign::hex(&scope[..12]).to_ascii_uppercase();
        Some(format!(
            "DO_COMPUTE_{slot}_{}",
            self.generation.to_ascii_uppercase()
        ))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "operation", deny_unknown_fields)]
pub enum Command {
    Check {
        region: String,
    },
    CreateVolume {
        run: String,
        region: String,
        gib: u16,
    },
    FindVolume {
        run: String,
        region: String,
        fence: bool,
    },
    /// Creates the run's Droplet with no volume; the volume follows it (a team with no
    /// Droplet may not create a volume).
    ///
    /// `size` is one of [`crate::digitalocean_ingest::SIZES`]; absent means the default
    /// [`crate::digitalocean_ingest::SIZE`], so a command without it reads as it always has. A
    /// broker older than `size` refuses a command that names one (unknown field), so it never
    /// launches a different size than the one approved.
    LaunchDroplet {
        run: String,
        region: String,
        script: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<String>,
    },
    /// Reads DigitalOcean's size list for one allowed size in `region`
    /// ([`crate::digitalocean_ingest::offered`]). Creates nothing.
    Size {
        region: String,
        slug: String,
    },
    /// Attaches the run's volume to the run's Droplet once both are recorded and found.
    AttachVolume {
        run: String,
        region: String,
        volume: String,
        droplet: u64,
    },
    FindDroplet {
        run: String,
        region: String,
        fence: bool,
    },
    DropletIp {
        run: String,
        region: String,
        id: u64,
    },
    RemoveDroplet {
        run: String,
        region: String,
        id: u64,
    },
    RemoveVolume {
        run: String,
        region: String,
        id: String,
    },
}

/// A missing provider row after a recorded create is still ambiguous. A winning
/// create fence independently proves that the broker never started the provider create.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lookup<T> {
    Found(T),
    Unresolved,
    NeverCreated,
}

impl<T> From<Option<T>> for Lookup<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Unresolved, Self::Found)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub pin: Pin,
    pub command: Command,
}
