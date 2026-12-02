//! Named source references and the linked Data Worker's credential verification contract.

use serde::{Deserialize, Serialize};

pub const READY_PATH: &str = "/ingest/source/verify";
pub const SOURCES_BINDING: &str = "INGEST_SOURCE_BINDINGS";

/// A generation is an opaque reference, assigned when a new owning-account key slot is staged.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub name: String,
    pub scope: String,
    pub generation: String,
}

pub fn valid_generation(generation: &str) -> bool {
    generation.len() == 43
        && generation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The exact settings deployed with the owning-account Worker, established by the instance plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bound {
    pub reference: Reference,
    pub slot: String,
    pub provider: String,
    /// The approved team or project for providers that scope credentials to one.
    pub owner: Option<String>,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
}

impl Bound {
    /// Use the existing bounded provider formats and construct an endpoint without any user URL.
    pub fn endpoint(&self) -> Option<String> {
        let region = &self.region;
        if region.is_empty()
            || region.len() > 32
            || !region
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return None;
        }
        match self.provider.as_str() {
            "digitalocean" => Some(format!("https://{region}.digitaloceanspaces.com")),
            "backblaze" => Some(format!("https://s3.{region}.backblazeb2.com")),
            "scaleway" => Some(format!("https://s3.{region}.scw.cloud")),
            _ => None,
        }
    }
}

/// Use a bounded, stable Workers binding name even when the alias is at its maximum length.
pub fn slot(instance: &str, account: &str, reference: &Reference) -> String {
    let input = format!(
        "ingest-source-v1\0{instance}\0{account}\0{}\0{}\0{}",
        reference.name, reference.scope, reference.generation,
    );
    let hash = super::datastore::sha256_hex(input.as_bytes());
    format!("INGEST_SRC_{}", &hash[..40])
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Verify {
    pub instance: String,
    pub reference: Reference,
    /// Omitted for a permission probe, otherwise the requested prefix inside the approved scope.
    pub prefix: Option<String>,
}

/// Signed exact-key sampling and HEAD readiness; older Workers have no route here.
pub const HEAD_SAMPLE_PATH: &str = "/ingest/source/head-sample";
/// Version of the HEAD sample and runner HEAD contracts.
pub const HEAD_VERSION: u32 = 1;
/// Limit each sample RPC to well below the Data Worker's subrequest limit.
pub const HEAD_SAMPLE_KEYS: usize = 24;
/// Leave room in the sample body for the instance and pinned source reference.
pub const HEAD_SAMPLE_KEY_JSON: usize = REQUEST_MAX - 1024;

/// Exact keys to sample. An empty array checks HEAD support and the bound credential only.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadSample {
    pub instance: String,
    pub reference: Reference,
    pub keys: Vec<String>,
}

/// Versioned response for exact-key sampling; it cannot be confused with a LIST result.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadSampleReply<T> {
    pub head_version: u32,
    pub instance: String,
    pub reference: Reference,
    pub objects: Vec<T>,
}

pub const RUN_PATH: &str = "/ingest/source/read";
pub const RUN_ENV: &str = "INGEST_MANAGED_SOURCE";
pub const RUN_MAX_MS: i64 = super::managed_destination::MAX_GRANT_MS;
pub const GET_MAX_SECONDS: u32 = 60;
pub const REQUEST_MAX: usize = 32 * 1024;
pub const RESPONSE_MAX: usize = 4 * 1024 * 1024;

/// An opaque runner credential for the account's exact approved source and run.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerSource {
    pub origin: String,
    pub grant: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunGrant {
    pub instance: String,
    pub run: String,
    pub reference: Reference,
    pub prefix: String,
    /// Optional sorted exact scope. A grant with this list cannot list or read other keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    pub issued_ms: i64,
    pub expires_ms: i64,
}

impl RunGrant {
    fn valid(&self, now: i64) -> bool {
        !self.instance.is_empty()
            && self.instance.len() <= 160
            && super::container_job::valid_run(&self.run)
            && valid_generation(&self.reference.scope)
            && valid_generation(&self.reference.generation)
            && valid_read_path(&self.prefix)
            && self.issued_ms <= now
            && now < self.expires_ms
            && self.expires_ms.saturating_sub(self.issued_ms) <= RUN_MAX_MS
    }

    /// Is the approved source reference and prefix still deployed?
    pub fn within(&self, bound: &Bound) -> bool {
        self.reference == bound.reference && self.prefix.starts_with(&bound.prefix)
    }

    /// Does the deployed binding and the run scope allow this object?
    pub fn permits(&self, bound: &Bound, key: &str) -> bool {
        self.within(bound)
            && key.starts_with(&self.prefix)
            && read_key_refusal(key).is_none()
            && self.contains_key(key)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.keys
            .as_ref()
            .is_none_or(|keys| keys.binary_search_by(|k| k.as_str().cmp(key)).is_ok())
    }

    pub fn get_lifetime(&self, now: i64) -> Option<u32> {
        let remaining = self.expires_ms.saturating_sub(now) / 1000;
        (remaining > 0).then(|| remaining.min(i64::from(GET_MAX_SECONDS)) as u32)
    }
}

/// A prefix a grant may name: at most 1024 bytes, no `.`/`..` segment, and no ASCII control
/// character (C0 or DEL, so no CR, LF or NUL). C1 controls (U+0080 to U+009F) are allowed: keys
/// written through Windows-1252 carry them (U+0092 for a curly apostrophe), and signed paths
/// percent-encode every non-ASCII byte. An object key is held to less ([`read_key_refusal`]).
pub fn valid_read_path(value: &str) -> bool {
    value.len() <= 1024
        && !value.chars().any(|c| c.is_ascii_control())
        && !value
            .split('/')
            .any(|segment| matches!(segment, "." | ".."))
}

/// Why an object key cannot be signed for a read, as a short reason code (never the key), or
/// none. A signed path percent-encodes every byte but `A-Za-z0-9-._~` and `/`, so spaces, `+`,
/// `#`, `?`, `%`, apostrophes, any Unicode (either normal form) and control characters sign as
/// they are: macOS names a folder's custom icon `Icon\r`, and a bucket backed up from a Mac
/// holds one for each such folder (the likely 32 keys a DigitalOcean run was refused twice over).
/// What is refused:
/// - `key_too_long`: over S3's 1024 bytes;
/// - `nul_character`: a NUL, which no provider stores and an XML listing cannot carry;
/// - `dot_segment`: a `.` or `..` segment, which an HTTP client resolves away (percent-encoded
///   too), so the object read would not be the one signed.
pub fn read_key_refusal(key: &str) -> Option<&'static str> {
    if key.len() > 1024 {
        Some("key_too_long")
    } else if key.contains('\0') {
        Some("nul_character")
    } else if key.split('/').any(|segment| matches!(segment, "." | "..")) {
        Some("dot_segment")
    } else {
        None
    }
}

/// Why the owning Data Worker refuses to sign a download of `key` for `grant` under `bound`: a
/// short reason code it answers with HTTP 403 (never the key), or none when it signs it. The
/// same check as [`RunGrant::permits`], with the reason said.
pub fn key_refusal(grant: &RunGrant, bound: &Bound, key: &str) -> Option<&'static str> {
    if !grant.within(bound) {
        return Some("source_scope_changed");
    }
    scoped_key_refusal(&grant.prefix, key)
        .or_else(|| (!grant.contains_key(key)).then_some("outside_keys"))
}

/// Check a read key against an already approved prefix, without exposing the key in a refusal.
pub fn scoped_key_refusal(prefix: &str, key: &str) -> Option<&'static str> {
    if key.is_empty() {
        return Some("empty_key");
    }
    read_key_refusal(key).or_else(|| (!key.starts_with(prefix)).then_some("outside_prefix"))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Read {
    List {
        after: Option<String>,
        cursor: Option<String>,
    },
    Head {
        key: String,
    },
    Get {
        key: String,
    },
    /// Up to [`GET_MANY`] presigned downloads at once, in order (docs/plans/ingest-bytes.md).
    /// An older Data Worker answers 400 and the runner signs one at a time.
    GetMany {
        keys: Vec<String>,
    },
}

/// Most keys in one `get_many`.
pub const GET_MANY: usize = 64;
/// Most key bytes in one `get_many`, so the request stays under [`REQUEST_MAX`].
pub const GET_MANY_KEY_BYTES: usize = 24 * 1024;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub url: String,
}

/// The answer to `get_many`: one presigned URL per key, in order.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Downloads {
    pub urls: Vec<String>,
}

/// Whether `keys` is a `get_many` batch the Data Worker signs: 1 to [`GET_MANY`] keys, at
/// most [`GET_MANY_KEY_BYTES`] in all, each non-empty.
pub fn valid_batch(keys: &[String]) -> bool {
    (1..=GET_MANY).contains(&keys.len())
        && keys.iter().map(String::len).sum::<usize>() <= GET_MANY_KEY_BYTES
        && keys.iter().all(|k| !k.is_empty())
}

fn signed(key: &[u8], body: &str) -> Option<hmac::Hmac<sha2::Sha256>> {
    use hmac::Mac;
    if key.is_empty() {
        return None;
    }
    let mut mac = hmac::Hmac::new_from_slice(key).ok()?;
    mac.update(b"pigeon-data-ingest-source-v1\n");
    mac.update(body.as_bytes());
    Some(mac)
}

pub fn issue(grant: &RunGrant, key: &[u8], now: i64) -> Option<String> {
    use hmac::Mac;
    if !grant.valid(now) {
        return None;
    }
    let body = super::managed_destination::hex(&serde_json::to_vec(grant).ok()?);
    let signature = super::managed_destination::hex(&signed(key, &body)?.finalize().into_bytes());
    let token = format!("{body}.{signature}");
    (token.len() <= REQUEST_MAX).then_some(token)
}

pub fn authenticate(token: &str, key: &[u8], instance: &str, now: i64) -> Option<RunGrant> {
    use hmac::Mac;
    if token.len() > REQUEST_MAX {
        return None;
    }
    let (body, signature) = token.split_once('.')?;
    signed(key, body)?
        .verify_slice(&super::managed_destination::unhex(signature)?)
        .ok()?;
    let grant: RunGrant = serde_json::from_slice(&super::managed_destination::unhex(body)?).ok()?;
    (grant.instance == instance && grant.valid(now)).then_some(grant)
}
