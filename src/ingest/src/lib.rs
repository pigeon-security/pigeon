//! The ingest runner's shared library: decide, for each file, whether R2 already holds it with
//! certainty, and record what was seen.
//!
//! This crate is pure: it has no Worker runtime and opens no network connection. It reads only
//! through the [`engine::Source`], [`engine::Dest`] and [`engine::Spool`] traits its callers
//! implement: the runner over HTTPS and a spool directory, the smoke suite in memory. It builds
//! for WASM and natively. The design is decision 13 of docs/plans/ingest.md.

pub mod admission;
pub mod archive;
pub mod archive_delete;
pub mod audit;
pub mod backblaze;
pub mod backup_digest;
pub mod backup_inventory;
pub mod backup_upload;
pub mod batch;
pub mod browse;
pub mod browse_call;
pub mod browse_run;
pub mod catalog_cleanup;
pub mod container_job;
pub mod datastore;
pub mod datastore_stats;
pub mod decide;
pub mod dehydrate;
pub mod engine;
pub mod estimate;
pub mod export;
pub mod immutable_multipart;
pub mod index;
pub mod mail_backfill;
pub mod mail_digest;
pub mod managed_destination;

pub mod manifest;
pub mod metrics;
pub mod pickup;
pub mod protocol;
pub mod scaleway;
pub mod shard;
pub mod source_credentials;
pub mod timing;
pub mod transform_links;
pub mod unchanged;
pub mod watch;

use std::fmt;

/// The R2 key of a blob with this SHA-256 (64 lowercase hex): `blobs/sha256/{2}/{2}/{64}`, the
/// same scheme as `pigeon_email::ContentRef::key`.
pub fn blob_key(sha256: &str) -> String {
    let a = sha256.get(0..2).unwrap_or("00");
    let b = sha256.get(2..4).unwrap_or("00");
    format!("blobs/sha256/{a}/{b}/{sha256}")
}

/// What went wrong in a run. Every error is returned; nothing panics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The source refused or failed (listing or reading).
    Source(String),
    /// The destination refused or failed (HEAD, PUT, GET).
    Dest(String),
    /// Local reading, writing or spooling failed.
    Io(String),
    /// An archive could not be read.
    Archive(String),
    /// The job or a setting is not valid.
    Config(String),
    /// A part of this library that is not built yet.
    NotBuilt(&'static str),
    /// A create-only blob write found the key already holding the same blob: recorded as a
    /// duplicate, never an error.
    Exists,
    /// The run's write budget is spent: the run stops before the object, so it can be continued.
    Exhausted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Source(s) => write!(f, "source: {s}"),
            Error::Dest(s) => write!(f, "destination: {s}"),
            Error::Io(s) => write!(f, "local i/o: {s}"),
            Error::Archive(s) => write!(f, "archive: {s}"),
            Error::Config(s) => write!(f, "job: {s}"),
            Error::NotBuilt(s) => write!(f, "not built yet: {s}"),
            Error::Exists => write!(f, "destination: the blob already exists"),
            Error::Exhausted => write!(f, "destination: the run's write budget is spent"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}
