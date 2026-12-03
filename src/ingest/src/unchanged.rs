//! Skipping unchanged files (docs/plans/ingest-retry.md): before an object is downloaded, the
//! index is asked whether it already holds a stored sighting of the same source key. When it
//! does, with the same ETag and size, the object is recorded `unchanged` without being read.
//!
//! The rule, exactly: a listed top-level object (account, bucket, key, ETag, size) is unchanged
//! when the D1 index holds the sighting whose id is [`crate::manifest::line_id`] of that source
//! (no member chain), at depth 0, decided `upload` or `duplicate` in a run that is not a dry
//! run, whose SHA-256 has an `index_blobs` row (a live run's proof that R2 holds the blob), and
//! whose recorded ETag is non-empty and equal (as text) to the listing's ETag and whose size
//! equals the listing's size. The trust assumption: the source provider does not give an object
//! new bytes under the same key with the same ETag and size. That holds for S3-compatible
//! providers, whose ETag changes with every write of a key, whether it is an MD5 or (as for a
//! Backblaze B2 or S3 multipart upload) an opaque id that is not a content hash. `revalidate`
//! re-reads and re-hashes everything.
//!
//! One exception, opt-in: a ZIP selected by `reopen_kept_archives` is read and opened again
//! under the run's limits instead of being recorded unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::archive::Flag;
use crate::index::{MAX_PARAMS, Statement};
use crate::manifest::{Origin, ReopenKeptArchives, line_id};
use crate::metrics::Kind;

/// Most keys in one `sightings-many` request.
pub const MANY: usize = 500;
/// The largest `sightings-many` request and reply bodies.
pub const MANY_BODY: u64 = 512 * 1024;
pub const MANY_REPLY: u64 = 1024 * 1024;

/// What the index knows of one source object: its recorded identity and the blob it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub etag: Option<String>,
    pub size: u64,
    pub sha256: String,
    pub blake3: String,
    pub mime: String,
    pub kind: Kind,
    /// The flags of the stored sighting, as the index keeps them; those this build does not know
    /// are left out. Absent from an older Data Worker's reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<Flag>,
}

impl Known {
    /// Whether this stored ZIP is selected by the job's reopen mode.
    pub fn reopens(&self, mode: ReopenKeptArchives) -> bool {
        match mode {
            ReopenKeptArchives::Off => false,
            ReopenKeptArchives::Incomplete => self.kept_whole(),
            ReopenKeptArchives::All => self.mime == "application/zip",
        }
    }

    /// Whether the sighting is a zip an earlier run kept whole without opening it completely
    /// ([`Flag::reopens`]).
    pub fn kept_whole(&self) -> bool {
        self.mime == "application/zip" && self.flags.iter().any(|f| f.reopens())
    }
}

/// The flags of a sighting's comma-separated `flags` column; unknown names are left out.
pub fn parse_flags(text: &str) -> Vec<Flag> {
    text.split(',')
        .filter(|f| !f.is_empty())
        .filter_map(|f| serde_json::from_value(Value::String(f.to_string())).ok())
        .collect()
}

/// A `sightings-many` request: keys of one source of the run's job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SightingsMany {
    pub account: String,
    pub bucket: String,
    pub keys: Vec<String>,
}

/// A `sightings-many` reply: for each key in order, what the index knows, or none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SightingsReply {
    pub known: Vec<Option<Known>>,
}

/// Whether a request is well formed: 1 to [`MANY`] distinct keys.
pub fn valid_request(request: &SightingsMany) -> bool {
    let mut seen = std::collections::HashSet::new();
    (1..=MANY).contains(&request.keys.len())
        && !request.account.is_empty()
        && request
            .keys
            .iter()
            .all(|key| !key.is_empty() && seen.insert(key.as_str()))
}

/// Whether `listed` (the listing's ETag and size) is the object `known` recorded: the rule of
/// this module.
pub fn same(known: &Known, etag: Option<&str>, size: u64) -> bool {
    let etag = etag.filter(|e| !e.is_empty());
    etag.is_some()
        && known.etag.as_deref() == etag
        && known.size == size
        && crate::managed_destination::digest(&known.sha256)
}

/// The sighting id of a top-level object of (`account`, `bucket`) at `key`.
pub fn sighting_id(account: &str, bucket: &str, key: &str) -> String {
    line_id(
        &Origin {
            account: account.into(),
            bucket: bucket.into(),
            key: key.into(),
            etag: None,
            listed_size: 0,
            modified: None,
            mail: None,
        },
        &[],
    )
}

/// The statements that read what the index knows of `keys` of (`account`, `bucket`): the
/// sightings, by id, that prove a stored blob, joined with the blob. At most [`MAX_PARAMS`]
/// parameters each.
pub fn statements(account: &str, bucket: &str, keys: &[String]) -> Vec<Statement> {
    let per = MAX_PARAMS - 2;
    keys.chunks(per)
        .map(|chunk| {
            let mut params = vec![json!(account), json!(bucket)];
            params.extend(chunk.iter().map(|k| json!(sighting_id(account, bucket, k))));
            Statement {
                sql: format!(
                    "SELECT s.key, s.etag, s.size, s.sha256, b.blake3, b.mime, b.kind, s.flags \
FROM index_sightings s JOIN index_blobs b ON b.sha256 = s.sha256 \
WHERE s.account = ? AND s.bucket = ? AND s.id IN ({}) AND s.depth = 0 \
AND s.decision IN ('upload', 'duplicate') \
AND NOT EXISTS (SELECT 1 FROM index_runs r WHERE r.run = s.run AND r.dry_run = 1)",
                    vec!["?"; chunk.len()].join(", ")
                ),
                params,
            }
        })
        .collect()
}

/// The reply for `keys` from the rows of [`statements`] (`key, etag, size, sha256, blake3, mime,
/// kind, flags`, as D1 answers them), in `keys` order.
pub fn reply(keys: &[String], rows: &[Value]) -> SightingsReply {
    let mut by_key = std::collections::HashMap::new();
    for row in rows {
        let Some(key) = row["key"].as_str() else {
            continue;
        };
        let size = row["size"]
            .as_u64()
            .or_else(|| row["size"].as_f64().map(|f| f as u64));
        let kind = serde_json::from_value::<Kind>(row["kind"].clone()).unwrap_or(Kind::Other);
        let (Some(size), Some(sha256)) = (size, row["sha256"].as_str()) else {
            continue;
        };
        by_key.insert(
            key.to_string(),
            Known {
                etag: row["etag"].as_str().map(str::to_string),
                size,
                sha256: sha256.to_string(),
                blake3: row["blake3"].as_str().unwrap_or_default().to_string(),
                mime: row["mime"]
                    .as_str()
                    .unwrap_or("application/octet-stream")
                    .to_string(),
                kind,
                flags: parse_flags(row["flags"].as_str().unwrap_or_default()),
            },
        );
    }
    SightingsReply {
        known: keys.iter().map(|k| by_key.get(k).cloned()).collect(),
    }
}
