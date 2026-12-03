//! The historical mailbox runner's data plane in the instance's Data Worker.

use pigeon_ingest::audit::{PipelineKind, PipelineTerminal, terminal_object};
use worker::{Env, Error, Result};

use crate::{managed_dest::create_only, store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportError {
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
