//! What Data Ingest lets a person set (docs/plans/capability-options.md, the plan's worked
//! example): a collection of named bucket connections at `data.ingest.connections`, each with
//! its source settings, its read key and, for Scaleway and DigitalOcean sources on a linked
//! standalone Data Worker, its compute key; and a read check of the last runs.
//!
//! The steps of adding a connection are states `data_ingest_connections` answers per item
//! (`missing`, `configured`, `scope_changed`, `legacy_spaces_key`, `owning_account`; for compute,
//! `missing`, `ready`, `registered` under the provider's name), so the drawer only ever shows
//! the next action for the state: an `owning_account` key shows the slot it is kept in, and a
//! connection that may move there (`owning_account_generation`) offers "Use owning account". Large-file uploads are `data`'s, not here.

use crate::console::options::{
    Check, Connection, Credential, Held, Input, Offer, On, Options, Pattern, Probe, Problem, Put,
    PutValue, Rule, State, Summary, choice, hint, mono, optional_mono,
};
use crate::instances::record::Instance;

use super::{NAME, connections};

fn region(s: &str) -> bool {
    (2..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn bucket(s: &str) -> bool {
    (3..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !s.starts_with(['.', '-'])
        && !s.ends_with(['.', '-'])
}

fn prefix(s: &str) -> bool {
    s.len() <= 1024 && !s.chars().any(char::is_control)
}

fn project(s: &str) -> bool {
    super::net::scw_uuid(s)
}

fn source_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

const REGION: Pattern = Pattern {
    regex: "^[a-z0-9-]{2,32}$",
    check: region,
};
const BUCKET: Pattern = Pattern {
    regex: "^[A-Za-z0-9][A-Za-z0-9.-]{1,61}[A-Za-z0-9]$",
    check: bucket,
};
const PREFIX: Pattern = Pattern {
    regex: "^\\P{Cc}{0,1024}$",
    check: prefix,
};
const PROJECT: Pattern = Pattern {
    regex: "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    check: project,
};
const SOURCE_NAME: Pattern = Pattern {
    regex: "^[a-z0-9-]{1,32}$",
    check: source_name,
};

/// How `data_ingest_connections` says a connection's read key stands.
const KEY_STATES: &[(&str, State)] = &[
    ("configured", State::Saved),
    ("legacy_spaces_key", State::Saved),
    // The key lives in the owning account's Secrets Store, where pigeon cannot see it.
    ("owning_account", State::Saved),
    ("missing", State::Missing),
    (
        "scope_changed",
        State::NeedsAction("Scope changed. Replace the key."),
    ),
];

/// "Use owning account": on a linked instance with a standalone Data Worker, a connection
/// whose key pigeon keeps is offered a slot in the owning account's Secrets Store instead. It
/// stages the generation `data_ingest_connections` answers for it at
/// `source_generations.<name>` (docs/plans/ingest-bucket-connections.md); the listing then
/// answers `owning_account`, with the slot to create.
const USE_OWNING_ACCOUNT: Offer = Offer {
    id: "owning-account",
    label: "Use owning account",
    hint: "Stages a slot for this key in the owning account's Secrets Store; pigeon's own copy \
           is no longer used for this connection.",
    when: connections::OWNING_ACCOUNT_GENERATION,
    writes: &[Put {
        path: "source_generations.{key}",
        value: PutValue::Answer {
            tool: connections::LIST,
            at: connections::OWNING_ACCOUNT_GENERATION,
        },
    }],
};

/// How it says a connection's compute key stands, under `compute.<provider>`.
const COMPUTE_STATES: &[(&str, State)] = &[
    ("registered", State::Saved),
    ("ready", State::NeedsAction("Register the compute key.")),
    ("missing", State::Missing),
];

const fn compute(
    id: &'static str,
    label: &'static str,
    scope: &'static str,
    at: &'static str,
    set: &'static str,
) -> Credential {
    Credential {
        id,
        label,
        scope,
        input: Input::Single,
        shown_if: None,
        status: Probe {
            tool: connections::LIST,
            at,
            states: COMPUTE_STATES,
        },
        set,
        verify: None,
        held: None,
        offers: &[],
    }
}

/// Data Ingest's declaration.
pub const OPTIONS: Options = Options {
    on: On::Entry,
    effect: "Removes Data Ingest and its bucket connections from the record; saved keys are no \
             longer used.",
    summary: &[Summary::Count {
        path: "connections",
        noun: "bucket connection",
    }],
    settings: &[],
    connections: &[Connection::Collection {
        id: "connections",
        path: "connections",
        noun: "bucket connection",
        item: &[
            choice(
                "provider",
                "Provider",
                &[
                    ("digitalocean", "DigitalOcean Spaces"),
                    ("backblaze", "Backblaze B2"),
                    ("scaleway", "Scaleway Object Storage"),
                ],
            ),
            mono("region", "Region", REGION),
            mono("bucket", "Bucket", BUCKET),
            hint(
                optional_mono("prefix", "Prefix", PREFIX),
                "Leave blank to include the entire bucket.",
            ),
            hint(
                optional_mono("project", "Scaleway project ID", PROJECT),
                "Scaleway only: the project that owns the bucket.",
            ),
            hint(
                optional_mono("name", "Backblaze source name", SOURCE_NAME),
                "Backblaze only: a stable name for provenance, up to 32 characters; use the \
                 connection name.",
            ),
        ],
        credentials: &[
            Credential {
                id: "key",
                label: "Read key",
                scope: "read-only, this bucket",
                input: Input::Pair {
                    sep: ":",
                    first: "Access key ID",
                    second: "Secret access key",
                },
                shown_if: None,
                status: Probe {
                    tool: connections::LIST,
                    at: "state",
                    states: KEY_STATES,
                },
                set: connections::SET_KEY,
                verify: Some(connections::VERIFY),
                held: Some(Held {
                    at: "slot",
                    text: "Kept in the owning account's Secrets Store as {value}. Set checks the \
                           key and stores it there for you; then review and apply the Data plan.",
                }),
                offers: &[USE_OWNING_ACCOUNT],
            },
            compute(
                "scaleway-compute",
                "Scaleway compute key",
                "PROJECT_ID:SECRET_KEY for the bucket's project; stored in the linked account's \
                 Secrets Store",
                "compute.scaleway",
                super::scaleway_compute::SET,
            ),
            compute(
                "digitalocean-compute",
                "DigitalOcean compute key",
                "an API token for the approved team (Droplets and volumes); stored in the linked \
                 account's Secrets Store",
                "compute.digitalocean",
                super::digitalocean_compute::SET,
            ),
        ],
    }],
    checks: &[Check::Read {
        id: "runs",
        label: "Last ingest run",
        tool: crate::jobs::LIST,
        shown_if: None,
    }],
    rules: RULES,
    attention: None,
};

const RULES: &[Rule] = &[connection_rule, source_rule, runtime_rule];

fn problem(path: impl Into<String>, message: impl Into<String>) -> Problem {
    Problem {
        capability: NAME.into(),
        path: path.into(),
        message: message.into(),
    }
}

/// The bucket connections and their owning-account generations.
fn connection_rule(record: &Instance) -> Vec<Problem> {
    connections::problems(record)
        .into_iter()
        .map(|(path, message)| problem(path, message))
        .collect()
}

/// The single-source fields that predate named connections: a Scaleway source, and a
/// Backblaze source on a bucket separate from the Data backup.
fn source_rule(record: &Instance) -> Vec<Problem> {
    let Some(settings) = record.capabilities.get(NAME) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(why) = super::scaleway_source::field_problems(settings) {
        out.push(problem("scaleway", why));
    }
    if let Some(source) = &settings.backblaze {
        if let Err(why) = source.validate() {
            out.push(problem("backblaze", why));
        } else if crate::data_store::backup(record)
            .is_some_and(|backup| backup.bucket.eq_ignore_ascii_case(&source.bucket))
        {
            out.push(problem(
                "backblaze",
                "Backblaze ingest and backup must use separate buckets.",
            ));
        }
    }
    out
}

/// The Backblaze runner image the connections pin.
fn runtime_rule(record: &Instance) -> Vec<Problem> {
    crate::instances::data_ingest_runtime::record_problem(record)
        .map(|why| vec![problem("connections", why)])
        .unwrap_or_default()
}
