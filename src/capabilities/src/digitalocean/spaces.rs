//! The instance's optional read-only DigitalOcean Spaces connection.

use pigeon_cloud::digitalocean_spaces::Binding;
use pigeon_core::{crypto, s3};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Method, Result};

use crate::console::options::{
    Choices, Credential, Input, Kind, Pattern, Probe, Problem, Setting, State, hint, optional_mono,
};
use crate::console::write::Write;
use crate::ingest::probe::{self, Check, Status};
use crate::instances::record::Instance;
use crate::{Context, users::directory};

use super::{bad, expected, for_write, open_pat, team};

pub const STATUS: &str = "digitalocean_spaces_status";
pub const VERIFY: &str = "digitalocean_spaces_verify";
pub const SET_KEY: &str = "digitalocean-spaces-key-set";

// ---- its options (console::options): the binding's three settings and its key ----

/// The Spaces regions, as the region setting's choices: [`REGIONS`](pigeon_cloud::digitalocean_spaces::REGIONS)
/// with a label each (the smoke test checks they are the same list).
pub const REGION_CHOICES: &[(&str, &str)] = &[
    ("ams3", "Amsterdam (ams3)"),
    ("atl1", "Atlanta (atl1)"),
    ("blr1", "Bangalore (blr1)"),
    ("fra1", "Frankfurt (fra1)"),
    ("lon1", "London (lon1)"),
    ("mkc1", "Kansas City (mkc1)"),
    ("nyc3", "New York (nyc3)"),
    ("ric1", "Richmond (ric1)"),
    ("sfo2", "San Francisco (sfo2)"),
    ("sfo3", "San Francisco (sfo3)"),
    ("sgp1", "Singapore (sgp1)"),
    ("syd1", "Sydney (syd1)"),
    ("tor1", "Toronto (tor1)"),
];

/// A binding with this region and prefix and `bucket`, checked as the platform checks one.
fn valid(region: &str, bucket: &str, prefix: &str) -> bool {
    Binding {
        region: region.into(),
        bucket: bucket.into(),
        prefix: prefix.into(),
    }
    .validate()
    .is_ok()
}

fn bucket_ok(s: &str) -> bool {
    valid("nyc3", s, "")
}

fn prefix_ok(s: &str) -> bool {
    valid("nyc3", "bucket", s)
}

const BUCKET: Pattern = Pattern {
    regex: "^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$",
    check: bucket_ok,
};

const PREFIX: Pattern = Pattern {
    regex: "^[^\\u0000-\\u001f\\u007f-\\u009f]{0,1024}$",
    check: prefix_ok,
};

/// The binding at `spaces`: region, bucket and prefix. Leaving all three blank keeps Spaces
/// off (the record drops the empty `spaces`); region and bucket go together, which the
/// record's own shape requires.
pub const SETTINGS: [Setting; 3] = [
    Setting {
        path: "spaces.region",
        label: "Spaces region",
        hint: "Leave region and bucket blank to keep Spaces off.",
        kind: Kind::Choice {
            choices: Choices::Fixed(REGION_CHOICES),
            default: None,
        },
        optional: true,
        shown_if: None,
    },
    hint(
        optional_mono("spaces.bucket", "Spaces bucket", BUCKET),
        "Lowercase letters, digits and -, 3 to 63 characters.",
    ),
    hint(
        optional_mono("spaces.prefix", "Spaces prefix", PREFIX),
        "At most 1024 bytes, no control characters. Leave blank to check the bucket root.",
    ),
];

/// The Spaces key: a read-only key limited to the bucket, shown once a bucket is set.
pub const CREDENTIAL: Credential = Credential {
    id: "spaces",
    label: "Spaces key",
    scope: "read-only, this bucket",
    input: Input::Pair {
        sep: ":",
        first: "Access key ID",
        second: "Secret access key",
    },
    shown_if: Some("spaces.bucket"),
    status: Probe {
        tool: STATUS,
        at: "state",
        states: &[
            ("connected", State::Verified),
            (
                "unverified",
                State::NeedsAction("The Spaces source changed. Replace the Spaces key."),
            ),
            ("missing", State::Missing),
        ],
    },
    set: SET_KEY,
    verify: Some(VERIFY),
    held: None,
    offers: &[],
};

/// The binding, as `Binding::validate` checks it, for a problem its three settings' own
/// checks do not already name (they check the same: a supported region, a bucket name, a
/// prefix). Named at `spaces`.
pub fn rule(record: &Instance) -> Vec<Problem> {
    let Some(spaces) = record
        .capabilities
        .get(super::NAME)
        .and_then(|s| s.spaces.as_ref())
    else {
        return Vec::new();
    };
    let named = !REGION_CHOICES.iter().any(|(r, _)| *r == spaces.region)
        || !bucket_ok(&spaces.bucket)
        || !prefix_ok(&spaces.prefix);
    match spaces.validate() {
        Err(why) if !named => vec![Problem {
            capability: super::NAME.into(),
            path: "spaces".into(),
            message: format!("Spaces: {why}."),
        }],
        _ => Vec::new(),
    }
}

/// An enabled provider and a valid approved binding are both required.
pub fn binding(record: &Instance) -> Option<&Binding> {
    team(record)?;
    record
        .capabilities
        .get(super::NAME)?
        .spaces
        .as_ref()
        .filter(|s| s.validate().is_ok())
}

fn required(record: &Instance) -> Result<&Binding> {
    binding(record).ok_or_else(|| bad("Spaces is not configured on the approved instance"))
}

pub fn key(instance: &str) -> String {
    format!("digitalocean-spaces-key:{instance}")
}

fn context(record: &Instance, binding: &Binding) -> Result<Vec<u8>> {
    let team = expected(record)?;
    Ok(format!(
        "pigeon:digitalocean-spaces:v1\0{instance}\0{team}\0{region}\0{bucket}\0{prefix}",
        instance = record.id,
        region = binding.region,
        bucket = binding.bucket,
        prefix = binding.prefix,
    )
    .into_bytes())
}

#[derive(Serialize, Deserialize)]
struct Saved {
    team_id: String,
    binding: Binding,
    sealed: String,
}

async fn saved(env: &Env, instance: &str) -> Result<Option<Saved>> {
    let value = directory(env, "setting.get", json!({"key": key(instance)})).await?;
    value
        .as_str()
        .map(|text| {
            serde_json::from_str(text)
                .map_err(|_| bad("the saved Spaces connection could not be read"))
        })
        .transpose()
}

fn current(saved: &Saved, record: &Instance, binding: &Binding) -> bool {
    &saved.binding == binding && team(record) == Some(saved.team_id.as_str())
}

pub(super) async fn status(record: &Instance, env: &Env) -> Result<Value> {
    let binding = required(record)?;
    let state = match saved(env, &record.id).await? {
        None => "missing",
        Some(saved) if current(&saved, record, binding) => "connected",
        Some(_) => "unverified",
    };
    Ok(json!({
        "instance": record.id,
        "region": binding.region,
        "bucket": binding.bucket,
        "prefix": binding.prefix,
        "state": state,
    }))
}

pub(crate) async fn legacy_generation(
    record: &Instance,
    env: &Env,
    binding: &Binding,
) -> Result<Option<String>> {
    if self::binding(record) != Some(binding) {
        return Ok(None);
    }
    Ok(saved(env, &record.id)
        .await?
        .filter(|saved| current(saved, record, binding))
        .map(|saved| pigeon_core::oauth::hash(&saved.sealed)))
}

pub(crate) async fn legacy_credential(
    record: &Instance,
    env: &Env,
    binding: &Binding,
) -> Result<Option<(String, s3::Keys)>> {
    if self::binding(record) != Some(binding) {
        return Ok(None);
    }
    let Some(saved) = saved(env, &record.id)
        .await?
        .filter(|saved| current(saved, record, binding))
    else {
        return Ok(None);
    };
    let key = crate::linked::sealing_key(env).await?;
    let plaintext = crypto::open(&key, &saved.sealed, &context(record, binding)?)
        .await
        .map_err(|_| bad("the saved Spaces key could not be opened"))?;
    let pair =
        std::str::from_utf8(&plaintext).map_err(|_| bad("the saved Spaces key is invalid"))?;
    Ok(Some((
        pigeon_core::oauth::hash(&saved.sealed),
        s3::parse_keys(pair)?,
    )))
}

pub(crate) async fn open_keys(record: &Instance, env: &Env, binding: &Binding) -> Result<s3::Keys> {
    legacy_credential(record, env, binding)
        .await?
        .map(|(_, keys)| keys)
        .ok_or_else(|| bad("set a read-only Spaces key for the approved bucket before verifying"))
}

pub(super) async fn verify(record: &Instance, env: &Env) -> Result<Value> {
    let binding = required(record)?;
    let keys = open_keys(record, env, binding).await?;
    let pat = open_pat(record, env).await?;
    crate::cloud_scope::verify_digitalocean_spaces(record, &pat, &keys).await?;
    Ok(json!({"instance": record.id, "verified": true}))
}

pub(crate) fn allows_prefix(approved: &str, prefix: &str) -> bool {
    prefix.starts_with(approved) && prefix.len() <= 1024 && !prefix.chars().any(char::is_control)
}

/// List one page within the approved binding for a data-ingest preflight.
pub(crate) async fn ingest_sample(
    record: &Instance,
    env: &Env,
    prefix: &str,
) -> Result<s3::Listing> {
    let binding = required(record)?;
    if !allows_prefix(&binding.prefix, prefix) {
        return Err(bad(
            "the requested prefix is outside the approved Spaces binding",
        ));
    }
    let keys = open_keys(record, env, binding).await?;
    let endpoint = s3::Endpoint {
        base: format!("https://{}.digitaloceanspaces.com", binding.region),
        region: binding.region.clone(),
    };
    let query = s3::list_objects_query(Some(prefix).filter(|p| !p.is_empty()), None, 1000, None);
    let mut response = s3::send(
        Method::Get,
        &endpoint,
        &s3::object_path(&binding.bucket, ""),
        &query,
        &[],
        &keys,
    )
    .await?;
    s3::parse_list_objects(&response.text().await?)
}

/// Read metadata for each supplied key in the approved Spaces binding, without LIST.
pub async fn ingest_key_sample(
    record: &Instance,
    env: &Env,
    keys: &[String],
) -> Result<s3::Listing> {
    let binding = required(record)?;
    if let Some(code) = keys
        .iter()
        .find_map(|key| pigeon_ingest::source_credentials::scoped_key_refusal(&binding.prefix, key))
    {
        return Err(bad(&format!("a Spaces key cannot be read ({code})")));
    }
    let credential = open_keys(record, env, binding).await?;
    let endpoint = s3::Endpoint {
        base: format!("https://{}.digitaloceanspaces.com", binding.region),
        region: binding.region.clone(),
    };
    let objects = s3::head_objects(&endpoint, &binding.bucket, keys, &credential).await?;
    Ok(s3::Listing {
        objects,
        prefixes: Vec::new(),
        next: None,
    })
}

/// The card checks of a Spaces key (A3): its format, then the team's API token and
/// DigitalOcean's answer for the key: its exact read grant on the bucket and a bounded listing
/// of the approved prefix. Stores nothing.
pub(crate) async fn checks(env: &Env, record: &Instance, pair: &str) -> Result<Vec<Check>> {
    let binding = required(record)?;
    let (format, keys) = probe::pair(pair, 1024);
    let Some(keys) = keys else {
        return Ok(vec![format]);
    };
    let Ok(pat) = open_pat(record, env).await else {
        return Ok(vec![
            format,
            Check::new(
                "token",
                "API token",
                Status::Fail,
                "Set the DigitalOcean API token (with spaces_key:read) first: it is what checks a Spaces key.",
            ),
        ]);
    };
    let granted = crate::cloud_scope::verify_digitalocean_spaces(record, &pat, &keys).await;
    let grant = probe::from_result(
        "grant",
        "Key grant and listing",
        granted,
        &format!(
            "Read-only on {}, and it lists {}.",
            binding.bucket,
            if binding.prefix.is_empty() {
                "the bucket".to_string()
            } else {
                format!("the prefix {}", binding.prefix)
            }
        ),
        &format!(
            "DigitalOcean did not confirm a key with only a read grant on {}.",
            binding.bucket
        ),
    );
    let mut more = vec![format!("bucket: {}", binding.bucket)];
    if !binding.prefix.is_empty() {
        more.push(format!("prefix: {}", binding.prefix));
    }
    let grant = match grant.code.clone() {
        Some(code) => grant.code(format!("{code} \u{b7} {}", more.join(" \u{b7} "))),
        None => grant.code(more.join(" \u{b7} ")),
    };
    Ok(vec![format, grant, sealed_slot()])
}

/// The `slot` check of a DigitalOcean credential pigeon keeps.
pub(crate) fn sealed_slot() -> Check {
    Check::new(
        "slot",
        "Where it is kept",
        Status::Ok,
        "Sealed by pigeon for the approved team; replaced only by another approved Set.",
    )
}

pub(super) async fn check_write(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = for_write(cx.env, &w.target).await?;
    required(&record)?;
    Ok(Value::Null)
}

pub(super) async fn save(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = for_write(cx.env, &w.target).await?;
    let binding = required(&record)?;
    let pair = w.change["value"].as_str().unwrap_or_default();
    let key = crate::linked::sealing_key(cx.env).await?;
    probe::refuse(&checks(cx.env, &record, pair).await?)?;
    let sealed = crypto::seal(&key, pair.as_bytes(), &context(&record, binding)?).await?;
    let value = serde_json::to_string(&Saved {
        team_id: expected(&record)?.to_string(),
        binding: binding.clone(),
        sealed,
    })?;
    directory(
        cx.env,
        "digitalocean.spaces.put",
        json!({"target":w.target,"value": value}),
    )
    .await?;
    Ok(json!({"instance": record.id, "verified": true}))
}
