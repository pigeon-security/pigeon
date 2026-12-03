//! The historical mailbox runner's data plane in the instance's Data Worker.

use pigeon_email::Source;
use pigeon_ingest::audit::{PipelineKind, PipelineTerminal, terminal_object};
use worker::{Env, Error, Result};

use crate::{mail, managed_dest::create_only, store};

pub use mail::Imported as ImportOutcome;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportError {
    Invalid,
    TooLarge,
    Capacity,
    Transient,
}

/// Probe the main D1 before starting a bounded batch. The scheduler holds its checkpoint
/// when writes are paused. Both mail and attachment sightings are written to the main D1.
pub async fn check_capacity(env: &Env) -> std::result::Result<(), ImportError> {
    match store::mail_capacity_issue(env).await {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(ImportError::Capacity),
        Err(_) => Err(ImportError::Transient),
    }
}

/// An acknowledgment means the R2 objects and the complete D1 mail batch are durable.
/// Retrying after an interrupted publish adds the same source sighting at most once.
pub async fn ingest(
    env: &Env,
    raw: &[u8],
    source: Source,
) -> std::result::Result<ImportOutcome, ImportError> {
    process(store::Runtime::new(env), raw, source).await
}

/// Read the same exact-match evidence for a trial without publishing payloads or D1 sightings.
pub async fn dry_run(
    env: &Env,
    raw: &[u8],
    source: Source,
) -> std::result::Result<ImportOutcome, ImportError> {
    process(store::Runtime::dry_run(env), raw, source).await
}

async fn process(
    runtime: store::Runtime<'_>,
    raw: &[u8],
    source: Source,
) -> std::result::Result<ImportOutcome, ImportError> {
    mail::import(&runtime, raw, source, &store::now_rfc3339())
        .await
        .map_err(|reason| match reason {
            mail::NOT_STORED => ImportError::Transient,
            mail::TOO_LARGE => ImportError::TooLarge,
            _ => ImportError::Invalid,
        })
}

/// The scheduler retains a terminal record until this write succeeds. Its content-addressed
/// audit key allows the scheduler to replay a write after a lost acknowledgment.
pub async fn audit(env: &Env, instance: &str, terminal: &PipelineTerminal) -> Result<()> {
    let object = terminal_object(instance, PipelineKind::EmailIngest, terminal)
        .ok_or_else(|| Error::RustError("invalid email backfill terminal".into()))?;
    env.bucket("JOBS_AUDIT")?
        .put(&object.key, object.json)
        .only_if(create_only())
        .execute()
        .await?;
    Ok(())
}
