//! Portable, redacted terminal records for Data pipeline Jobs.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineKind {
    DigitaloceanIngest,
    ScalewayIngest,
    BackblazeIngest,
    BackblazeBackup,
    EmailIngest,
}

impl PipelineKind {
    fn name(self) -> &'static str {
        match self {
            Self::DigitaloceanIngest => "digitalocean-ingest",
            Self::ScalewayIngest => "scaleway-ingest",
            Self::BackblazeIngest => "backblaze-ingest",
            Self::BackblazeBackup => "backblaze-backup",
            Self::EmailIngest => "email-ingest",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineOutcome {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    /// The runner stopped itself at its approved time or write cap, with a checkpoint to
    /// continue from (docs/plans/jobs-unified.md). Older records say `cancelled` for this.
    StoppedAtCap,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cleanup {
    Confirmed,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MailParseFailure {
    Empty,
    MissingHeaders,
    ResourceLimit,
}

fn zero(count: &u64) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineCounts {
    pub examined: u64,
    pub stored: u64,
    pub duplicates: u64,
    pub failed: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    #[serde(default, skip_serializing_if = "zero")]
    pub parse_failed: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub parse_failures: std::collections::BTreeMap<MailParseFailure, u64>,
}

impl PipelineCounts {
    pub fn record_parse_failure(&mut self, reason: MailParseFailure) {
        self.parse_failed += 1;
        *self.parse_failures.entry(reason).or_default() += 1;
    }
}

/// Contains no provider credentials, object keys, mailbox names, or arbitrary error text.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineTerminal {
    pub run_id: String,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub outcome: PipelineOutcome,
    pub cleanup: Option<Cleanup>,
    pub counts: PipelineCounts,
    pub estimated_usd_micros: Option<u64>,
    /// Why the run failed, where the pipeline records one (the B2 backup does). Older
    /// receipts have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<FailureReason>,
}

/// The category of a failed B2 backup copy (docs/plans/backblaze-backup.md, "Failures").
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    /// B2 answered a backup request with a 4xx, or with an answer the copy cannot use.
    B2Refused,
    /// B2 could not be reached, or answered 408, 429 or 5xx.
    B2Unavailable,
    /// The Data object changed, or disappeared, while it was copied.
    SourceChanged,
    /// A content-addressed Data blob does not hash to the checksum in its key.
    ChecksumMismatch,
    /// B2 already holds a different object at the backup key.
    ExistingDiffers,
    /// The B2 copy has no active retention lock.
    NoRetention,
    /// The destination's configuration, key or bucket checks failed.
    Config,
    /// The object cannot be backed up as it is (its key is too long, or it has too many parts).
    Unsupported,
    /// A Data, D1 or Queue call of the Worker itself failed.
    Internal,
    /// A category this reader does not know, from a newer writer.
    #[serde(other)]
    Other,
}

/// A short, redacted reason for a failed copy: a fixed category, the HTTP status and the
/// provider's error `<Code>`. Never an object key, a bucket name, a URL, a message or a
/// credential.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FailureReason {
    pub category: FailureCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// The longest provider error code a receipt keeps.
pub const FAILURE_CODE_MAX: usize = 64;

impl FailureReason {
    pub fn new(category: FailureCategory) -> Self {
        Self {
            category,
            status: None,
            code: None,
        }
    }

    /// A provider code fit for a receipt: ASCII letters, digits, `.`, `_` and `-`, cut to
    /// [`FAILURE_CODE_MAX`]. Anything else is dropped.
    pub fn clean_code(code: &str) -> Option<String> {
        let code = code.trim();
        let kept: String = code.chars().take(FAILURE_CODE_MAX).collect();
        (!kept.is_empty()
            && kept
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')))
        .then_some(kept)
    }

    fn valid(&self) -> bool {
        self.code
            .as_deref()
            .is_none_or(|code| Self::clean_code(code).as_deref() == Some(code))
            && self
                .status
                .is_none_or(|status| (100..=599).contains(&status))
    }
}

pub struct AuditObject {
    pub key: String,
    pub json: Vec<u8>,
}

fn path_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub fn terminal_object(
    instance: &str,
    kind: PipelineKind,
    terminal: &PipelineTerminal,
) -> Option<AuditObject> {
    let valid_instance = if instance.contains('.') {
        instance.len() <= 253
            && instance.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && label.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && label.ends_with(|c: char| c.is_ascii_alphanumeric())
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
    } else {
        instance.len() <= 64
            && instance.matches('/').count() <= 1
            && instance.split('/').all(path_component)
    };
    if !valid_instance
        || terminal.run_id.len() > 96
        || !path_component(&terminal.run_id)
        || terminal.finished_ms < terminal.started_ms
        || terminal
            .reason
            .as_ref()
            .is_some_and(|reason| !reason.valid())
    {
        return None;
    }

    #[derive(Serialize)]
    struct Record<'a> {
        schema_version: u8,
        instance_id: &'a str,
        job_type: &'static str,
        run_id: &'a str,
        job: &'a PipelineTerminal,
    }

    let job_type = kind.name();
    let json = serde_json::to_vec(&Record {
        schema_version: 1,
        instance_id: instance,
        job_type,
        run_id: &terminal.run_id,
        job: terminal,
    })
    .ok()?;
    let digest = Sha256::digest(&json);
    let key = format!(
        "audit/v1/instances/{}/jobs/{job_type}/{}/terminal/{digest:x}.json",
        instance.replace('/', "%2F"),
        terminal.run_id
    );
    Some(AuditObject { key, json })
}
