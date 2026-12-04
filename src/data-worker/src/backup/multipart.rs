//! Resumable backup of one immutable R2 object version across Queue deliveries.
use pigeon_ingest::audit::{Cleanup, FailureCategory, FailureReason};
use pigeon_ingest::backup_digest::BackupDigest;
use pigeon_ingest::backup_inventory::{CLAIM_PROGRESS, INSERT_PROGRESS, Message, SAVE_PROGRESS};
use pigeon_ingest::datastore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use worker::{D1Database, Env};

use super::{
    Batch, Copy, Failure, MAX_PARTS, Outcome, PART_BYTES, Source, Target, audit_at, fail,
    misconfigured, target,
};

/// One invocation may own the checkpoint for its full Queue wall-time budget. The same
/// Queue message can acquire its lease again when Cloudflare redelivers it.
const LEASE_MS: u64 = 15 * 60 * 1000 + 1000;

#[derive(Deserialize, Serialize)]
struct Progress {
    generation: String,
    key: String,
    etag: String,
    size: u64,
    started_ms: u64,
    stage: Stage,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum Stage {
    Hash {
        digest: BackupDigest,
    },
    Upload {
        sha: String,
        id: Option<String>,
        parts: Vec<String>,
        digest: BackupDigest,
    },
    Done {
        copied: Option<bool>,
        finished_ms: u64,
        cleanup: Option<bool>,
        audited: bool,
        /// Why a copy that ended without one failed. Older checkpoints have none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<FailureReason>,
    },
}

fn now() -> u64 {
    worker::js_sys::Date::now() as u64
}

fn message(generation: &str, id: &str) -> Message {
    Message::Multipart {
        generation: generation.into(),
        id: id.into(),
    }
}

pub(super) async fn enqueue(
    env: &Env,
    generation: String,
    source: &Source<'_>,
    started_ms: u64,
) -> Outcome<()> {
    let id = datastore::sha256_hex(
        &serde_json::to_vec(&(&generation, source.key, &source.etag, source.size)).map_err(
            |_| {
                fail(
                    FailureCategory::Internal,
                    "could not identify the backup object version",
                )
            },
        )?,
    );
    let progress = Progress {
        generation,
        key: source.key.into(),
        etag: source.etag.clone(),
        size: source.size,
        started_ms,
        stage: Stage::Hash {
            digest: BackupDigest::default(),
        },
    };
    let body = encode(&progress)?;
    let db = env.d1("DB").map_err(misconfigured)?;
    db.prepare(INSERT_PROGRESS)
        .bind(&[crate::store::js(&json!(id)), crate::store::js(&json!(body))])?
        .run()
        .await?;
    env.queue("BACKUP_QUEUE")
        .map_err(misconfigured)?
        .send(message(&progress.generation, &id))
        .await?;
    Ok(())
}

fn encode(progress: &Progress) -> Outcome<String> {
    serde_json::to_string(progress).map_err(|_| {
        fail(
            FailureCategory::Internal,
            "could not encode the backup checkpoint",
        )
    })
}

async fn claim(db: &D1Database, id: &str, owner: &str) -> Outcome<bool> {
    let now = now();
    let changed = crate::store::run_changes(
        db,
        CLAIM_PROGRESS,
        &[
            crate::store::js(&json!(owner)),
            crate::store::js(&json!(now + LEASE_MS)),
            crate::store::js(&json!(id)),
            crate::store::js(&json!(now)),
        ],
    )
    .await?;
    Ok(changed == 1)
}

/// Persist before queueing continuation. If enqueue fails, redelivery reloads this checkpoint.
async fn save(
    db: &D1Database,
    id: &str,
    owner: &str,
    progress: &Progress,
    release: bool,
) -> Outcome<()> {
    let changed = crate::store::run_changes(
        db,
        SAVE_PROGRESS,
        &[
            crate::store::js(&json!(encode(progress)?)),
            crate::store::js(&json!(id)),
            crate::store::js(&json!(owner)),
            crate::store::js(&json!(u8::from(release))),
        ],
    )
    .await?;
    if changed != 1 {
        return Err(fail(
            FailureCategory::Internal,
            "the backup checkpoint lease changed",
        ));
    }
    Ok(())
}

fn done(copied: Option<bool>, cleanup: Option<bool>, reason: Option<FailureReason>) -> Stage {
    Stage::Done {
        copied,
        finished_ms: now(),
        cleanup,
        audited: false,
        reason,
    }
}

async fn advance(env: &Env, batch: &mut Batch, progress: &mut Progress) -> Outcome<()> {
    let internal = |detail: &str| fail(FailureCategory::Internal, detail);
    let source = Source {
        bucket: env.bucket("DATA").map_err(misconfigured)?,
        key: &progress.key,
        etag: progress.etag.clone(),
        size: progress.size,
    };
    match &mut progress.stage {
        Stage::Hash { digest } => {
            let offset = digest.bytes();
            let left = source
                .size
                .checked_sub(offset)
                .ok_or_else(|| internal("invalid backup hash checkpoint"))?;
            if left == 0 || !offset.is_multiple_of(PART_BYTES) {
                return Err(internal("invalid backup hash offset"));
            }
            let bytes = source.read(offset, left.min(PART_BYTES)).await?;
            if left > PART_BYTES {
                digest
                    .update(&bytes)
                    .ok_or_else(|| internal("invalid backup hash range"))?;
            } else {
                let sha = digest
                    .clone()
                    .finish(&bytes)
                    .ok_or_else(|| internal("invalid backup hash tail"))?;
                if source.key.starts_with("blobs/sha256/")
                    && source.key != pigeon_ingest::blob_key(&sha)
                {
                    return Err(fail(
                        FailureCategory::ChecksumMismatch,
                        "the Data blob does not match the checksum in its key",
                    ));
                }
                progress.stage = Stage::Upload {
                    sha,
                    id: None,
                    parts: Vec::new(),
                    digest: BackupDigest::default(),
                };
            }
        }
        Stage::Upload {
            sha,
            id,
            parts,
            digest,
        } => {
            let destination = datastore::backup_object_key(source.key, sha);
            let Some(upload) = id.as_deref() else {
                let target = target(env, batch).await?;
                if target.exists(&destination, sha, source.size).await? {
                    progress.stage = done(Some(false), None, None);
                } else {
                    *id = Some(
                        target
                            .begin_multipart(source.key, &destination, sha)
                            .await?,
                    );
                }
                return Ok(());
            };
            let part_count = parts.len() as u64;
            let expected_parts = source.size.div_ceil(PART_BYTES);
            if part_count > expected_parts {
                return Err(internal(
                    "the backup checkpoint has too many uploaded parts",
                ));
            }
            let offset = part_count * PART_BYTES;
            if part_count == expected_parts {
                let target = target(env, batch).await?;
                if target.exists(&destination, sha, source.size).await? {
                    // Could be retrying an accepted completion or racing an identical old copy.
                    let clean = target.abort_multipart(&destination, upload).await.is_ok();
                    progress.stage = done(Some(true), Some(clean), None);
                    return Ok(());
                }
                target
                    .complete_multipart(&destination, upload, parts)
                    .await?;
                if !target.exists(&destination, sha, source.size).await? {
                    return Err(fail(
                        FailureCategory::B2Refused,
                        "B2 did not confirm the protected multipart copy",
                    ));
                }
                progress.stage = done(Some(true), Some(true), None);
                return Ok(());
            }
            if digest.bytes() != offset {
                return Err(internal("invalid backup upload checksum checkpoint"));
            }
            let remaining = source.size - offset;
            let bytes = source.read(offset, remaining.min(PART_BYTES)).await?;
            if remaining > PART_BYTES {
                digest
                    .update(&bytes)
                    .ok_or_else(|| internal("invalid backup multipart range"))?;
            } else if digest.clone().finish(&bytes).as_ref() != Some(sha) {
                return Err(fail(
                    FailureCategory::SourceChanged,
                    "the Data object changed while copying",
                ));
            }
            let target = Target::open(env).await?;
            parts.push(
                target
                    .put_part(&destination, upload, parts.len() + 1, &bytes)
                    .await?,
            );
        }
        Stage::Done { .. } => {}
    }
    Ok(())
}

async fn abort(env: &Env, progress: &Progress) -> Option<bool> {
    let Stage::Upload {
        sha, id: Some(id), ..
    } = &progress.stage
    else {
        return None;
    };
    let destination = datastore::backup_object_key(&progress.key, sha);
    Some(match Target::open(env).await {
        Ok(target) => target.abort_multipart(&destination, id).await.is_ok(),
        Err(_) => false,
    })
}

pub async fn resume(
    env: &Env,
    batch: &mut Batch,
    generation: &str,
    id: &str,
    owner: &str,
    final_attempt: bool,
) -> Outcome<()> {
    let internal = |detail: &str| fail(FailureCategory::Internal, detail);
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(internal("invalid backup checkpoint ID"));
    }
    if env.var("BACKUP_AUDIT_REQUIRED").is_ok() {
        env.bucket("JOBS_AUDIT").map_err(misconfigured)?;
    }
    let db = env.d1("DB").map_err(misconfigured)?;
    if !claim(&db, id, owner).await? {
        // An active worker will enqueue the next checkpoint. An expired duplicate has no work.
        return Ok(());
    }
    let body = db
        .prepare("SELECT body FROM backup_progress WHERE id = ?1")
        .bind(&[crate::store::js(&json!(id))])?
        .first::<String>(Some("body"))
        .await?
        .ok_or_else(|| internal("backup checkpoint disappeared"))?;
    let mut progress: Progress =
        serde_json::from_str(&body).map_err(|_| internal("invalid backup checkpoint"))?;
    if progress.generation != generation
        || progress.size <= PART_BYTES
        || progress.size.div_ceil(PART_BYTES) > MAX_PARTS
    {
        return Err(internal(
            "backup checkpoint is outside the approved generation",
        ));
    }

    if let Err(err) = advance(env, batch, &mut progress).await {
        if !final_attempt {
            // Do not save an in-memory hash mutation if the matching part was not confirmed.
            // Redelivery of this same message can reacquire its lease and retry the same part.
            return Err(err);
        }
        worker::console_log!("backup checkpoint failed for the last time: {err}");
        progress.stage = done(None, abort(env, &progress).await, Some(err.reason));
    }
    if matches!(progress.stage, Stage::Done { audited: false, .. }) {
        // Commit the stable terminal time and outcome before writing the receipt.
        save(&db, id, owner, &progress, false).await?;
    }
    if let Stage::Done {
        copied,
        finished_ms,
        cleanup,
        audited,
        reason,
    } = &mut progress.stage
    {
        if !*audited {
            // A multipart copy that ended without one is a failure, never a missing object.
            let result = copied
                .map(|stored| {
                    Some(Copy {
                        size: progress.size,
                        stored,
                        scheduled: false,
                    })
                })
                .ok_or_else(|| Failure {
                    reason: reason
                        .clone()
                        .unwrap_or_else(|| FailureReason::new(FailureCategory::Internal)),
                    detail: "the multipart backup copy did not complete".into(),
                });
            audit_at(
                env,
                id,
                progress.started_ms,
                *finished_ms,
                cleanup.map(|clean| {
                    if clean {
                        Cleanup::Confirmed
                    } else {
                        Cleanup::Unconfirmed
                    }
                }),
                &result,
            )
            .await?;
            *audited = true;
        }
        return save(&db, id, owner, &progress, true).await;
    }
    save(&db, id, owner, &progress, true).await?;
    env.queue("BACKUP_QUEUE")
        .map_err(misconfigured)?
        .send(message(generation, id))
        .await?;
    Ok(())
}
