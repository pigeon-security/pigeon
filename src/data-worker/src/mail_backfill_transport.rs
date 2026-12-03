//! Resumable historical reads, one immutable message version per checkpoint.

use std::time::Duration;

use pigeon_email::Source;
use serde::{Deserialize, Serialize};
use worker::{Bucket, Conditional, Env, Range, Storage};

use super::{BatchError, Run, persist, provider_error};
use crate::{
    mail::Imported,
    mail_backfill_imap::Session,
    mail_large::{CHUNK_BYTES, Staged},
    now_ms,
};

/// Saved separately from the folder's last committed UID inside the same run record.
#[derive(Deserialize, Serialize)]
pub(super) struct Transfer {
    id: String,
    source: Source,
    provider_version: Option<String>,
    staged: Staged,
    receipt: Option<Imported>,
    #[serde(default)]
    cleaned: bool,
    #[serde(default)]
    failure: Option<ReadFailure>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum ReadFailure {
    ImapMessageDisappeared,
    ExportFileChanged,
}

impl ReadFailure {
    fn from_reason(reason: &str) -> Option<Self> {
        match reason {
            "message_disappeared" => Some(Self::ImapMessageDisappeared),
            "export_file_changed" => Some(Self::ExportFileChanged),
            _ => None,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::ImapMessageDisappeared => "message_disappeared",
            Self::ExportFileChanged => "export_file_changed",
        }
    }
}

pub(super) enum Input<'a> {
    Imap {
        session: &'a mut Session,
        uid: u32,
    },
    Export {
        data: &'a Bucket,
        key: String,
        sha256: &'a str,
    },
}

impl Input<'_> {
    async fn stat(&mut self, deadline: i64) -> Result<(u64, Option<String>), BatchError> {
        match self {
            Self::Imap { session, uid } => {
                let size = session
                    .message_size(*uid, time_left(deadline))
                    .await
                    .map_err(provider_error)?;
                Ok((size, None))
            }
            Self::Export { data, key, .. } => {
                let object = data
                    .head(key.as_str())
                    .await
                    .map_err(|_| BatchError::Retry("export_unavailable"))?
                    .ok_or(BatchError::Message("export_file_missing"))?;
                Ok((object.size(), Some(object.etag())))
            }
        }
    }

    async fn read(
        &mut self,
        version: Option<&str>,
        offset: u64,
        length: u64,
        deadline: i64,
    ) -> Result<Vec<u8>, BatchError> {
        match self {
            Self::Imap { session, uid } => session
                .fetch_range(*uid, offset, length as usize, time_left(deadline))
                .await
                .map_err(provider_error),
            Self::Export { data, key, .. } => {
                let object = data
                    .get(key.as_str())
                    .only_if(Conditional {
                        etag_matches: version.map(str::to_owned),
                        ..Default::default()
                    })
                    .range(Range::OffsetWithLength { offset, length })
                    .execute()
                    .await
                    .map_err(|_| BatchError::Retry("export_unavailable"))?;
                let body = object
                    .as_ref()
                    .and_then(worker::Object::body)
                    .ok_or(BatchError::Message("export_file_changed"))?;
                let bytes = body
                    .bytes()
                    .await
                    .map_err(|_| BatchError::Retry("export_unavailable"))?;
                if bytes.len() as u64 != length {
                    return Err(BatchError::Message("export_file_changed"));
                }
                Ok(bytes)
            }
        }
    }
}

fn time_left(deadline: i64) -> Duration {
    Duration::from_millis((deadline - now_ms()).max(1) as u64)
}

fn checkpoint_id(run: &str, source: &Source) -> Result<String, BatchError> {
    // Source contains the raw mailbox's identity and its UIDVALIDITY or the export entry.
    let locator = match source {
        Source::Imap {
            server,
            account,
            mailbox,
            mailbox_raw,
            uid_validity,
            uid,
            ..
        } => {
            serde_json::json!([
                server,
                account,
                mailbox_raw.as_ref().unwrap_or(mailbox),
                uid_validity,
                uid
            ])
        }
        Source::ProtonExport {
            account,
            export_id,
            entry,
            ..
        } => {
            serde_json::json!([account, export_id, entry])
        }
        _ => return Err(BatchError::Stop("invalid_historical_source")),
    };
    let identity = serde_json::to_vec(&(run, locator))
        .map_err(|_| BatchError::Stop("invalid_historical_source"))?;
    Ok(pigeon_ingest::datastore::sha256_hex(&identity))
}

pub(super) fn pending_uid(run: &Run, raw_mailbox: &str, validity: u32) -> Option<u32> {
    match &run.transfer.as_ref()?.source {
        Source::Imap {
            mailbox,
            mailbox_raw,
            uid_validity,
            uid,
            ..
        } if mailbox_raw.as_deref().unwrap_or(mailbox) == raw_mailbox
            && *uid_validity == validity =>
        {
            Some(*uid)
        }
        _ => None,
    }
}

/// A permanent provider failure can arrive after many chunks have been staged. Keep its
/// reason across cleanup alarms and publication retries until the source cursor is recorded.
pub(super) async fn finish_failure(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
    reason: &'static str,
) -> Result<bool, BatchError> {
    let Some(transfer) = &mut run.transfer else {
        return Ok(true);
    };
    transfer.failure = ReadFailure::from_reason(reason);
    persist(storage, run).await?;
    let transfer = run
        .transfer
        .as_mut()
        .ok_or(BatchError::Stop("transfer_missing"))?;
    if run.dry_run || transfer.cleaned {
        return Ok(true);
    }
    transfer.cleaned = transfer
        .staged
        .cleanup_step(env)
        .await
        .map_err(data_unavailable)?;
    let cleaned = transfer.cleaned;
    persist(storage, run).await?;
    Ok(cleaned)
}

/// Drop a stale or terminated transfer in bounded batches. A receipt stays available
/// for replay until the scheduler commits the source cursor and clears the checkpoint.
pub(super) async fn discard(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
) -> Result<bool, BatchError> {
    if let Some(transfer) = &mut run.transfer
        && !transfer.cleaned
        && !run.dry_run
        && !transfer
            .staged
            .cleanup_step(env)
            .await
            .map_err(data_unavailable)?
    {
        persist(storage, run).await?;
        return Ok(false);
    }
    run.transfer = None;
    persist(storage, run).await?;
    Ok(true)
}

fn data_unavailable(_: worker::Error) -> BatchError {
    BatchError::Retry("data_unavailable")
}

/// A false progress result leaves the UID or export offset untouched. Every transfer
/// operation has a checkpoint, and a tick admits only bounded fetches and writes.
pub(super) async fn advance(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
    source: &Source,
    mut input: Input<'_>,
    deadline: i64,
) -> Result<Option<(Imported, u64)>, BatchError> {
    let id = checkpoint_id(&run.id, source)?;
    if run
        .transfer
        .as_ref()
        .is_some_and(|pending| pending.id != id)
        && !discard(env, storage, run).await?
    {
        return Ok(None);
    }
    if run.transfer.is_none() {
        if now_ms() >= deadline {
            return Ok(None);
        }
        let (size, provider_version) = input.stat(deadline).await?;
        let staged = Staged::new(id.clone(), size).ok_or(BatchError::Message(
            "message_exceeds_immutable_storage_limit",
        ))?;
        run.transfer = Some(Transfer {
            id,
            source: source.clone(),
            provider_version,
            staged,
            receipt: None,
            cleaned: false,
            failure: None,
        });
        persist(storage, run).await?;
    }
    if let Some(failure) = run.transfer.as_ref().and_then(|transfer| transfer.failure) {
        return Err(BatchError::Message(failure.reason()));
    }
    let dry_run = run.dry_run;
    for _ in 0..24 {
        if now_ms() >= deadline {
            return Ok(None);
        }
        let transfer = run
            .transfer
            .as_mut()
            .expect("transfer checkpoint initialized");
        let size = transfer.staged.size();
        let offset = transfer.staged.offset();
        if let Some(receipt) = transfer.receipt.as_ref() {
            if transfer.cleaned || dry_run {
                return Ok(Some((receipt.clone(), size)));
            }
            transfer.cleaned = transfer
                .staged
                .cleanup_step(env)
                .await
                .map_err(data_unavailable)?;
        } else if offset < size {
            let raw = input
                .read(
                    transfer.provider_version.as_deref(),
                    offset,
                    CHUNK_BYTES.min(size - offset),
                    deadline,
                )
                .await?;
            transfer
                .staged
                .accept_chunk(env, offset, &raw, dry_run)
                .await
                .map_err(data_unavailable)?;
        } else {
            if let Input::Export { sha256, .. } = &input
                && transfer
                    .staged
                    .content()
                    .as_ref()
                    .map(|content| content.sha256.as_str())
                    != Some(sha256)
            {
                return Err(BatchError::Message("export_file_changed"));
            }
            if transfer
                .staged
                .publish_step(env, dry_run)
                .await
                .map_err(data_unavailable)?
                .is_some()
            {
                transfer.receipt = if dry_run {
                    let version = transfer.provider_version.as_deref();
                    let mut source_error = None;
                    let result = transfer
                        .staged
                        .finish_from(env, source.clone(), true, async |offset, length| {
                            let mut pos = offset;
                            let end = offset + length;
                            let mut joined = Vec::with_capacity(length as usize);
                            while pos < end {
                                let length = CHUNK_BYTES.min(end - pos);
                                match input.read(version, pos, length, deadline).await {
                                    Ok(raw) => joined.extend_from_slice(&raw),
                                    Err(error) => {
                                        source_error = Some(error);
                                        return Err(crate::fail(
                                            "historical dry run source became unavailable",
                                        ));
                                    }
                                }
                                pos += length;
                            }
                            Ok(joined)
                        })
                        .await;
                    if let Some(error) = source_error {
                        return Err(error);
                    }
                    result.map_err(data_unavailable)?
                } else {
                    transfer
                        .staged
                        .finish(env, source.clone(), false)
                        .await
                        .map_err(data_unavailable)?
                };
            }
        }
        persist(storage, run).await?;
    }
    Ok(None)
}
