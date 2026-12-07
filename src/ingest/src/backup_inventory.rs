//! Checkpoint messages for enumerating an instance's existing Data bucket into a backup queue.
use serde::{Deserialize, Serialize};

pub const PAGE_SIZE: u32 = 48;

/// The queue's initial R2 event may be delivered more than once.
pub const INSERT_PROGRESS: &str =
    "INSERT OR IGNORE INTO backup_progress (id, body) VALUES (?1, ?2)";

/// Redelivery of a claimed message resumes its own lease. Other messages cannot race a part.
pub const CLAIM_PROGRESS: &str = "UPDATE backup_progress SET lease_owner = ?1, lease_until = ?2
     WHERE id = ?3 AND (lease_owner IS NULL OR lease_owner = ?1 OR lease_until <= ?4)";

/// A stale worker cannot replace a checkpoint. Hold the lease while delivering a terminal audit.
pub const SAVE_PROGRESS: &str = "UPDATE backup_progress SET body = ?1,
     lease_owner = CASE WHEN ?4 THEN NULL ELSE lease_owner END,
     lease_until = CASE WHEN ?4 THEN 0 ELSE lease_until END
     WHERE id = ?2 AND lease_owner = ?3";

#[derive(Deserialize, Serialize)]
#[serde(tag = "pigeon_backup", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    Inventory {
        generation: String,
        cursor: Option<String>,
    },
    Copy {
        generation: String,
        key: String,
        etag: String,
    },
    Multipart {
        generation: String,
        id: String,
    },
    /// One page of a dehydrate verify run (`crate::dehydrate`): the R2 listing `cursor` to
    /// continue from, the page's number and the totals of the pages before it, so a page
    /// delivered again counts the same. `run` names the run (its manifest generation).
    Verify {
        generation: String,
        run: String,
        page: u32,
        cursor: Option<String>,
        frozen_since_ms: u64,
        min_retention_days: u32,
        totals: crate::dehydrate::Totals,
        bucket_checks: Option<crate::dehydrate::BucketChecks>,
    },
    /// A verify page's large objects, hashed one bounded range per delivery
    /// (`crate::dehydrate::LargeHashing`) before the page runs again with their SHA-256s: the
    /// page's own arguments, as its `Verify` message carried them, and the hashing so far.
    VerifyLarge {
        generation: String,
        run: String,
        page: u32,
        cursor: Option<String>,
        frozen_since_ms: u64,
        min_retention_days: u32,
        totals: crate::dehydrate::Totals,
        bucket_checks: Option<crate::dehydrate::BucketChecks>,
        hashing: crate::dehydrate::LargeHashing,
    },
    /// One step of a Data export (`crate::export`, docs/plans/data-export.md), under the
    /// export generation the Worker binds (`export`), beside the backup's.
    Export {
        generation: String,
        export: String,
        step: crate::export::Step,
    },
}

impl Message {
    pub fn generation(&self) -> &str {
        match self {
            Self::Inventory { generation, .. }
            | Self::Copy { generation, .. }
            | Self::Multipart { generation, .. }
            | Self::Verify { generation, .. }
            | Self::VerifyLarge { generation, .. }
            | Self::Export { generation, .. } => generation,
        }
    }
}

/// Generate at most one bounded page and its opaque continuation checkpoint.
pub fn next(
    generation: &str,
    input_cursor: Option<&str>,
    entries: Vec<(String, String)>,
    next_cursor: Option<String>,
) -> Option<Vec<Message>> {
    if entries.len() > PAGE_SIZE as usize
        || next_cursor
            .as_deref()
            .is_some_and(|next| Some(next) == input_cursor)
    {
        return None;
    }
    let mut out: Vec<Message> = entries
        .into_iter()
        .map(|(key, etag)| Message::Copy {
            generation: generation.into(),
            key,
            etag,
        })
        .collect();
    if let Some(cursor) = next_cursor {
        out.push(Message::Inventory {
            generation: generation.into(),
            cursor: Some(cursor),
        });
    }
    Some(out)
}

/// Where the Data Worker keeps one inventory generation's progress in the instance's Jobs audit
/// bucket: beside its receipts, never naming an object. `instance` is escaped as the receipts'
/// keys escape it.
pub fn progress_key(instance: &str, generation: &str) -> String {
    format!(
        "audit/v1/instances/{}/backup-inventory/{generation}.json",
        instance.replace('/', "%2F")
    )
}

/// One inventory generation's progress, as the Data Worker writes it after each page it has
/// enqueued: whether a continuation cursor remains (`in_progress`) or the listing ended
/// (`finished`). It holds no cursor and no object name.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub schema_version: u8,
    pub generation: String,
    pub state: ProgressState,
    pub updated_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    InProgress,
    Finished,
}

impl Progress {
    /// The progress after a page whose continuation is `has_next`.
    pub fn after_page(generation: &str, has_next: bool, updated_ms: u64) -> Self {
        Self {
            schema_version: 1,
            generation: generation.into(),
            state: if has_next {
                ProgressState::InProgress
            } else {
                ProgressState::Finished
            },
            updated_ms,
        }
    }
}
