//! Read-only DigitalOcean connection verification against an approved instance's team.

use pigeon_cloud::compute::is_digitalocean_team_id;
use pigeon_core::{crypto, mcp::Tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::console::options::{
    self, Check, Connection, Credential as Cred, Input, Kind, On, Options, Pattern, Probe, Setting,
    State, Summary, mono, toggle,
};
use crate::console::write::Write;
use crate::ingest::probe;
use crate::instances::{
    self,
    record::Instance,
    tools::{Enabled, Registration},
};
use crate::{Call, Capability, Context, catalogue, users::directory};

pub mod compute;
pub mod health;
pub mod spaces;

pub const NAME: &str = "digitalocean";
pub const STATUS: &str = "digitalocean_status";
pub const VERIFY: &str = "digitalocean_verify";
pub const SET_TOKEN: &str = "digitalocean-token-set";
pub(crate) const TOKEN_KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;

// ---- its options (console::options; docs/plans/capability-options.md) ----

const TEAM_ID: Pattern = Pattern {
    regex: "^[A-Za-z0-9_-]{1,128}$",
    check: is_digitalocean_team_id,
};

/// The compute token: a separate token that may create, read and delete Droplets, shown
/// while runner checks are on. Saving it verifies it against the approved team.
const COMPUTE: Cred = Cred {
    id: "compute",
    label: "Compute token",
    scope: "account:read, droplet:create, droplet:read, droplet:delete, tag:create",
    input: Input::Single,
    shown_if: Some("droplet_health"),
    status: Probe {
        tool: health::STATUS,
        at: "credential",
        states: &[
            ("configured", State::Verified),
            (
                "unverified",
                State::NeedsAction("The compute token was saved for another team. Replace it."),
            ),
            ("missing", State::Missing),
        ],
    },
    set: health::SET_TOKEN,
    verify: None,
    held: None,
    offers: &[],
};

/// The runner check: [`health::plan`] reviewed, started with its fingerprint and a passkey,
/// followed, cancelled with the run's id.
const RUNNER: Check = Check::Planned {
    id: "runner",
    label: "Runner check",
    shown_if: Some("droplet_health"),
    status: health::STATUS,
    start: health::START,
    cancel: Some(health::CANCEL),
    facts: &[
        ("Region", "plan.region"),
        ("Size", "plan.size"),
        ("Droplet image", "plan.image"),
        ("Runner commit", "plan.commit"),
        ("Runtime limit (minutes)", "plan.max_minutes"),
        ("Estimated compute cost (USD)", "plan.estimated_usd"),
        ("Last run", "run.state"),
        ("Health", "run.health"),
    ],
};

/// What DigitalOcean lets a person set: the approved team, the optional Spaces binding and
/// runner checks; the API token, Spaces key and compute token; the runner check.
pub const OPTIONS: Options = Options {
    on: On::Entry,
    effect: "Removes the DigitalOcean settings from the record and its tools from the \
             instance; saved tokens and keys stay until replaced.",
    summary: &[
        Summary::Value { path: "team_id" },
        Summary::Value {
            path: "spaces.region",
        },
    ],
    settings: &[
        Setting {
            hint: "Letters, digits, - and _, up to 128. Verification checks that the token \
                   belongs to this team.",
            kind: Kind::Text {
                mono: true,
                pattern: Some(TEAM_ID),
                max: 128,
            },
            ..mono("team_id", "DigitalOcean team ID", TEAM_ID)
        },
        spaces::SETTINGS[0],
        spaces::SETTINGS[1],
        spaces::SETTINGS[2],
        options::hint(
            toggle("droplet_health", "Droplet runner checks"),
            "Each runner check needs a separate passkey approval before compute starts.",
        ),
    ],
    connections: &[
        Connection::Credential(Cred {
            id: "token",
            label: "API token",
            scope: "account:read (add spaces_key:read to verify a Spaces key)",
            input: Input::Single,
            shown_if: None,
            status: Probe {
                tool: STATUS,
                at: "state",
                states: &[
                    ("connected", State::Verified),
                    (
                        "unverified",
                        State::NeedsAction(
                            "The token was saved for another team. Replace the token.",
                        ),
                    ),
                    ("missing", State::Missing),
                ],
            },
            set: SET_TOKEN,
            verify: Some(VERIFY),
            held: None,
            offers: &[],
        }),
        Connection::Credential(spaces::CREDENTIAL),
        Connection::Credential(COMPUTE),
    ],
    checks: &[RUNNER],
    rules: &[spaces::rule],
    attention: None,
};

const TOOLS: [Registration; 2] = [
    Registration {
        name: STATUS,
        description: None,
        arguments: &[],
    },
    Registration {
        name: VERIFY,
        description: None,
        arguments: &[],
    },
];

const SPACES_TOOLS: &[Registration] = &[
    TOOLS[0],
    TOOLS[1],
    Registration {
        name: spaces::STATUS,
        description: None,
        arguments: &[],
    },
    Registration {
        name: spaces::VERIFY,
        description: None,
        arguments: &[],
    },
];

const HEALTH_TOOL: Registration = Registration {
    name: health::STATUS,
    description: None,
    arguments: &[],
};
const ACCOUNT_AND_HEALTH: &[Registration] = &[TOOLS[0], TOOLS[1], HEALTH_TOOL];
const SPACES_AND_HEALTH: &[Registration] = &[
    SPACES_TOOLS[0],
    SPACES_TOOLS[1],
    SPACES_TOOLS[2],
    SPACES_TOOLS[3],
    HEALTH_TOOL,
];

/// With runner checks on an instance with neither the `jobs` capability nor Data Ingest,
/// the jobs reads are this capability's (docs/plans/jobs-unified.md).
const ACCOUNT_HEALTH_JOBS: &[Registration] = &[
    TOOLS[0],
    TOOLS[1],
    HEALTH_TOOL,
    crate::jobs::TOOLS[0],
    crate::jobs::TOOLS[1],
];
const SPACES_HEALTH_JOBS: &[Registration] = &[
    SPACES_TOOLS[0],
    SPACES_TOOLS[1],
    SPACES_TOOLS[2],
    SPACES_TOOLS[3],
    HEALTH_TOOL,
    crate::jobs::TOOLS[0],
    crate::jobs::TOOLS[1],
];

pub fn instance_tools(record: &Instance) -> serde_json::Result<Enabled> {
    let health = health::enabled(record);
    let jobs = health && !crate::jobs::owned(record) && !crate::ingest::data_enabled(record);
    let tools = match (spaces::binding(record).is_some(), health, jobs) {
        (true, _, true) => SPACES_HEALTH_JOBS,
        (false, _, true) => ACCOUNT_HEALTH_JOBS,
        (true, true, false) => SPACES_AND_HEALTH,
        (true, false, false) => SPACES_TOOLS,
        (false, true, false) => ACCOUNT_AND_HEALTH,
        (false, false, false) => &TOOLS[..],
    };
    // Jobs › Runs was retired with the console timeline's phase 8: no view, only the reads.
    Ok(Enabled::when(team(record).is_some(), tools, &[]))
}

/// Jobs owns historical inspection independently of current provider connections.
pub fn jobs_instance_tools(record: &Instance) -> serde_json::Result<Enabled> {
    const HISTORY_TOOLS: &[Registration] = &[
        Registration {
            name: health::JOBS,
            description: None,
            arguments: &[],
        },
        Registration {
            name: health::JOB,
            description: None,
            arguments: &["id"],
        },
        crate::jobs::TOOLS[0],
        crate::jobs::TOOLS[1],
    ];
    Ok(Enabled::when(
        crate::jobs::owned(record),
        HISTORY_TOOLS,
        &[],
    ))
}

/// The approved identity, available only with both capabilities enabled.
pub fn team(record: &Instance) -> Option<&str> {
    if !catalogue::hosted_enabled(record, NAME)
        || !catalogue::hosted_enabled(record, crate::cloud_scope::NAME)
    {
        return None;
    }
    record
        .capabilities
        .get(NAME)?
        .team_id
        .as_deref()
        .filter(|id| is_digitalocean_team_id(id))
}

/// One fixed Directory setting per instance. The team IDs and ciphertext are not tool inputs.
pub fn token_key(instance: &str) -> String {
    format!("digitalocean-token:{instance}")
}

/// Bind the ciphertext to this purpose, instance, and team using unambiguous boundaries.
pub fn token_context(instance: &str, team_id: &str) -> Vec<u8> {
    format!("pigeon:digitalocean:v1\0{instance}\0{team_id}").into_bytes()
}

#[derive(Serialize, Deserialize)]
struct Credential {
    team_id: String,
    sealed: String,
}

fn bad(why: &str) -> Error {
    Error::RustError(why.into())
}

async fn approved(env: &Env, id: &str) -> Result<Instance> {
    instances::one(env, id)
        .await?
        .filter(|record| record.id == id && team(record).is_some())
        .ok_or_else(|| bad("DigitalOcean is not enabled on the approved instance"))
}

fn expected(record: &Instance) -> Result<&str> {
    team(record).ok_or_else(|| bad("DigitalOcean has no approved team"))
}

async fn credential(env: &Env, instance: &str) -> Result<Option<Credential>> {
    let value = directory(env, "setting.get", json!({ "key": token_key(instance) })).await?;
    value
        .as_str()
        .map(|s| {
            serde_json::from_str(s)
                .map_err(|_| bad("the saved DigitalOcean connection could not be read"))
        })
        .transpose()
}

/// Project only the public fields of the approved connection onto the status response.
pub fn connection_status(record: &Instance, saved_team: Option<&str>) -> Result<Value> {
    let expected = expected(record)?;
    let state = match saved_team {
        None => "missing",
        Some(team) if team == expected => "connected",
        Some(_) => "unverified",
    };
    Ok(json!({
        "instance": record.id,
        "enabled": true,
        "state": state,
        "team_id": expected
    }))
}

async fn status(record: &Instance, env: &Env) -> Result<Value> {
    let saved = credential(env, &record.id).await?;
    connection_status(record, saved.as_ref().map(|value| value.team_id.as_str()))
}

pub(crate) async fn open_pat(record: &Instance, env: &Env) -> Result<String> {
    let expected = expected(record)?;
    let saved = credential(env, &record.id)
        .await?
        .filter(|saved| saved.team_id == expected)
        .ok_or_else(|| bad("set a DigitalOcean token for the approved team before verifying"))?;
    let key = crate::linked::sealing_key(env).await?;
    let plaintext = crypto::open(&key, &saved.sealed, &token_context(&record.id, expected))
        .await
        .map_err(|_| bad("the saved DigitalOcean token could not be opened"))?;
    String::from_utf8(plaintext).map_err(|_| bad("the saved DigitalOcean token is invalid"))
}

async fn verify(record: &Instance, env: &Env) -> Result<Value> {
    let token = open_pat(record, env).await?;
    crate::cloud_scope::verify_digitalocean(record, &token).await?;
    Ok(json!({"instance": record.id, "verified": true}))
}

/// Compare the exact passkey target against the approved record before provider I/O.
pub fn matches_target(record: &Instance, target: &Value) -> bool {
    target["instance"].as_str() == Some(record.id.as_str())
        && target["version"].as_u64() == Some(record.version)
        && team(record).is_some_and(|id| target["team_id"].as_str() == Some(id))
}

async fn for_write(env: &Env, target: &Value) -> Result<Instance> {
    let id = target["instance"].as_str().unwrap_or_default();
    let record = approved(env, id).await?;
    if !matches_target(&record, target) {
        return Err(bad(
            "the approved DigitalOcean configuration changed; review it again",
        ));
    }
    Ok(record)
}

/// The card checks of a DigitalOcean API or provisioning token for `team` (A3): its format,
/// and DigitalOcean's own answer to `GET /v2/account` with it, which must name the team.
pub(crate) async fn token_checks(team: &str, token: &str) -> Vec<probe::Check> {
    let format = probe::token(token, 512, Some("dop_v1_"));
    if format.status == probe::Status::Fail {
        return vec![format];
    }
    let account = probe::digitalocean_token(token, team).await;
    vec![format, account, spaces::sealed_slot()]
}

/// The card checks of each credential write this capability makes, by action: the target
/// first (the approved team, and runner checks on for the provisioning token), then the
/// value's own checks. Never stores anything.
async fn credential_checks(cx: &Context<'_>, w: &Write<'_>) -> Result<Vec<probe::Check>> {
    let fail = |text: String| {
        vec![probe::Check::new(
            "team",
            "Approved team",
            probe::Status::Fail,
            text,
        )]
    };
    let record = match for_write(cx.env, &w.target).await {
        Ok(record) => record,
        Err(e) => return Ok(fail(e.to_string())),
    };
    let team = expected(&record)?;
    let value = w.change["value"].as_str().unwrap_or_default();
    match w.action.id {
        spaces::SET_KEY => spaces::checks(cx.env, &record, value).await,
        health::SET_TOKEN if !health::enabled(&record) => Ok(fail(
            "Turn on Droplet runner checks for this instance first.".into(),
        )),
        _ => Ok(token_checks(team, value).await),
    }
}

/// The `console::write::ACTIONS` ids this capability's writes handle; any other is refused.
pub const WRITES: &[&str] = &[
    SET_TOKEN,
    spaces::SET_KEY,
    health::SET_TOKEN,
    health::START,
    health::CANCEL,
];

async fn save(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = for_write(cx.env, &w.target).await?;
    let expected = expected(&record)?;
    let token = w.change["value"].as_str().unwrap_or_default();
    if token.len() > 512 {
        return Err(bad("the DigitalOcean token is too long"));
    }
    let key = crate::linked::sealing_key(cx.env).await?;
    probe::refuse(&token_checks(expected, token).await)?;
    let sealed = crypto::seal(&key, token.as_bytes(), &token_context(&record.id, expected)).await?;
    let value = serde_json::to_string(&Credential {
        team_id: expected.into(),
        sealed,
    })?;
    directory(
        cx.env,
        "digitalocean.token.put",
        json!({
            "target": w.target,
            "value": value,
        }),
    )
    .await?;
    Ok(json!({"instance": record.id, "verified": true}))
}

pub struct DigitalOcean;

impl Capability for DigitalOcean {
    fn name(&self) -> &'static str {
        NAME
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        vec![pigeon_core::versions::Component::began(
            NAME,
            pigeon_core::versions::Kind::Capability,
        )]
    }

    fn tools(&self) -> Vec<Tool> {
        vec![
            Tool::bare(
                STATUS,
                "Show the approved instance's DigitalOcean connection status.",
            ),
            Tool::bare(
                VERIFY,
                "Verify the saved DigitalOcean token with a read-only account check.",
            ),
            Tool::bare(
                spaces::STATUS,
                "Show status for the approved DigitalOcean Spaces binding.",
            ),
            Tool::bare(
                health::STATUS,
                "Show the approved temporary Droplet health plan and state.",
            ),
            Tool::bare(
                health::JOBS,
                "List temporary Droplet jobs recorded for this instance.",
            ),
            Tool {
                name: health::JOB,
                description: "Read one temporary Droplet job and its event history.",
                input_schema: json!({
                    "type": "object",
                    "properties": {"id": {"type": "string"}},
                    "required": ["id"]
                }),
            },
            Tool::bare(
                spaces::VERIFY,
                "Verify the approved DigitalOcean Spaces binding with one bounded read.",
            ),
        ]
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(async move {
            let scope = cx
                .instance
                .ok_or_else(|| bad("use the approved instance's MCP endpoint"))?;
            if matches!(tool, health::JOBS | health::JOB) {
                let instance = scope.instance();
                instances::one(cx.env, instance)
                    .await?
                    .filter(|record| {
                        record.id == instance && catalogue::hosted_enabled(record, catalogue::JOBS)
                    })
                    .ok_or_else(|| bad("Jobs is not enabled on the approved instance"))?;
                return if tool == health::JOBS {
                    health::jobs(cx.env, instance).await
                } else {
                    health::job(cx.env, instance, args["id"].as_str().unwrap_or_default()).await
                };
            }
            let record = approved(cx.env, scope.instance()).await?;
            match tool {
                STATUS => status(&record, cx.env).await,
                VERIFY => verify(&record, cx.env).await,
                spaces::STATUS => spaces::status(&record, cx.env).await,
                spaces::VERIFY => spaces::verify(&record, cx.env).await,
                health::STATUS => health::status(cx.env, &record).await,
                _ => Err(crate::unknown(tool)),
            }
        })
    }

    fn write_check<'a>(&'a self, cx: &'a Context<'a>, w: &'a Write<'a>) -> Call<'a> {
        Box::pin(async move {
            match w.action.id {
                spaces::SET_KEY => return spaces::check_write(cx, w).await,
                health::START | health::SET_TOKEN | health::CANCEL => {
                    return health::check_write(cx, w).await;
                }
                SET_TOKEN => {}
                other => return Err(bad(&format!("DigitalOcean makes no write `{other}`."))),
            }
            for_write(cx.env, &w.target).await?;
            Ok(Value::Null)
        })
    }

    /// The card checks of the three credential writes (docs/plans/console-approvals-home.md,
    /// A3), with DigitalOcean's own answers; the runner check's writes keep the default.
    fn write_probe<'a>(&'a self, cx: &'a Context<'a>, w: &'a Write<'a>) -> Call<'a> {
        Box::pin(async move {
            match w.action.id {
                SET_TOKEN | spaces::SET_KEY | health::SET_TOKEN => {
                    Ok(probe::answer(credential_checks(cx, w).await?))
                }
                _ => Ok(crate::cards::probe_default(self.write_check(cx, w).await)),
            }
        })
    }

    fn write_make<'a>(&'a self, cx: &'a Context<'a>, w: &'a Write<'a>) -> Call<'a> {
        Box::pin(async move {
            match w.action.id {
                spaces::SET_KEY => spaces::save(cx, w).await,
                health::START => health::start(cx, w).await,
                health::CANCEL => health::cancel(cx, w).await,
                health::SET_TOKEN => health::save_token(cx, w).await,
                SET_TOKEN => save(cx, w).await,
                other => Err(bad(&format!("DigitalOcean makes no write `{other}`."))),
            }
        })
    }
}
