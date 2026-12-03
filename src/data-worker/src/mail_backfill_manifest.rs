//! The private ingest history for mailbox runs.

use pigeon_email::Source;
use pigeon_ingest::{
    archive::Flag,
    audit::{PipelineCounts, PipelineOutcome},
    decide::{Reason, Verdict},
    manifest::{
        self, Checkpoint, Counters, JobIdentity, MailLocation, MailOrigin, ManifestLine, Member,
        Origin, Report, RunState, Status,
    },
    metrics::{Kind, normalise},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use worker::{Bucket, Env, Result};

use crate::{fail, mail::Imported, managed_dest::create_only};

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Progress {
    pub seq: u64,
    pub attachments: u64,
    pub parse_failed: u64,
    pub streamed: u64,
    pub skipped: u64,
}

pub(super) fn origin(provider: &str, source: &Source, size: u64) -> Option<Origin> {
    let (account, bucket, key, mail) = match source {
        Source::Imap {
            account,
            mailbox,
            uid_validity,
            uid,
            mailbox_raw,
            special_use,
            ..
        } => (
            account,
            mailbox_raw.clone().unwrap_or_else(|| mailbox.clone()),
            format!("{uid_validity}/{uid}"),
            MailOrigin {
                provider: provider.into(),
                mailbox: mailbox.clone(),
                special_use: special_use.clone(),
                location: MailLocation::Imap {
                    uid_validity: *uid_validity,
                    uid: *uid,
                },
            },
        ),
        Source::ProtonExport {
            account,
            export_id,
            entry,
            mailbox,
        } => (
            account,
            mailbox.clone().unwrap_or_else(|| "INBOX".into()),
            format!(
                "{export_id}/{}",
                pigeon_ingest::datastore::sha256_hex(entry.as_bytes())
            ),
            MailOrigin {
                provider: provider.into(),
                mailbox: mailbox.clone().unwrap_or_else(|| "INBOX".into()),
                special_use: Vec::new(),
                location: MailLocation::ProtonExport {
                    export_id: export_id.clone(),
                    entry_sha256: pigeon_ingest::datastore::sha256_hex(entry.as_bytes()),
                },
            },
        ),
        _ => return None,
    };
    Some(Origin {
        account: account.clone(),
        bucket: format!("mail:{provider}:{bucket}"),
        key,
        etag: None,
        listed_size: size,
        modified: None,
        mail: Some(mail),
    })
}

fn decision(duplicate: bool, dry_run: bool) -> (Verdict, Reason) {
    if duplicate {
        (Verdict::Duplicate, Reason::InR2)
    } else if dry_run {
        (Verdict::WouldUpload, Reason::New)
    } else {
        (Verdict::Upload, Reason::New)
    }
}

fn message(origin: Origin, at_ms: i64, verdict: Verdict, reason: Reason) -> ManifestLine {
    ManifestLine {
        id: manifest::line_id(&origin, &[]),
        size: origin.listed_size,
        origin,
        member: None,
        sha256: String::new(),
        blake3: String::new(),
        mime: "message/rfc822".into(),
        kind: Kind::Email,
        norm_name: String::new(),
        simhash: None,
        verdict,
        reason,
        flags: Vec::new(),
        hints: Vec::new(),
        r2_key: None,
        error: None,
        at_ms,
        not_opened: None,
        transform: Vec::new(),
        extracted: None,
    }
}

pub(super) fn failure(origin: Origin, at_ms: i64, error: &str) -> ManifestLine {
    let mut line = message(origin, at_ms, Verdict::Failed, Reason::Error);
    line.error = Some(error.into());
    line
}

pub(super) fn skipped_folder(
    provider: &str,
    account: &str,
    mailbox: &str,
    raw_mailbox: &str,
    special_use: Vec<String>,
    at_ms: i64,
    reason: &str,
) -> ManifestLine {
    let mut line = message(
        Origin {
            account: account.into(),
            bucket: format!("mail:{provider}:{raw_mailbox}"),
            key: "folder".into(),
            etag: None,
            listed_size: 0,
            modified: None,
            mail: Some(MailOrigin {
                provider: provider.into(),
                mailbox: mailbox.into(),
                special_use,
                location: MailLocation::Folder,
            }),
        },
        at_ms,
        Verdict::Skipped,
        Reason::Flagged,
    );
    line.error = Some(reason.into());
    line
}

pub(super) fn success(
    origin: Origin,
    at_ms: i64,
    dry_run: bool,
    receipt: &Imported,
    streamed: bool,
) -> Vec<ManifestLine> {
    let (verdict, reason) = decision(receipt.duplicate, dry_run);
    let mut raw = message(origin.clone(), at_ms, verdict, reason);
    raw.sha256 = receipt.id.clone();
    raw.blake3 = receipt.blake3.clone();
    raw.r2_key = Some(pigeon_ingest::blob_key(&raw.sha256));
    if !receipt.parsed {
        raw.flags.push(Flag::ParseFailed);
    }
    if streamed {
        raw.flags.push(Flag::OversizeStreamed);
    }
    std::iter::once(raw)
        .chain(
            receipt
                .attachments
                .iter()
                .enumerate()
                .map(|(i, attachment)| {
                    let (verdict, reason) = decision(attachment.duplicate, dry_run);
                    let mut line = message(origin.clone(), at_ms, verdict, reason);
                    let index = i as u64;
                    let name = attachment.filename.as_deref().unwrap_or_default();
                    let name = name.split(['/', '\\']).next_back().unwrap_or_default();
                    let (normal, _) = normalise(name);
                    let path: String = normal
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(256)
                        .collect();
                    line.id = manifest::line_id(&origin, &[index]);
                    line.sha256.clone_from(&attachment.content.sha256);
                    line.blake3.clone_from(&attachment.blake3);
                    line.size = attachment.content.size;
                    line.mime.clone_from(&attachment.media_type);
                    line.kind = match crate::mail::kind_of(&line.mime) {
                        "email" => Kind::Email,
                        "archive" => Kind::Archive,
                        "document" => Kind::Document,
                        "image" => Kind::Image,
                        "video" => Kind::Video,
                        "audio" => Kind::Audio,
                        _ => Kind::Other,
                    };
                    line.norm_name.clone_from(&path);
                    line.member = Some(Member {
                        parent_sha256: receipt.id.clone(),
                        path,
                        raw_name: String::new(),
                        index,
                        depth: 1,
                        chain: vec![index],
                    });
                    line.r2_key = Some(pigeon_ingest::blob_key(&line.sha256));
                    line
                }),
        )
        .collect()
}

pub(super) async fn job(
    env: &Env,
    run: &str,
    provider: &str,
    account: &str,
    dry_run: bool,
) -> Result<()> {
    let bucket = env.bucket("DATA")?;
    let key = manifest::job_key(run);
    let job = json!({
        "run": run,
        "instance": env.var("INSTANCE")?.to_string(),
        "dry_run": dry_run,
        "source": { "kind": "mail", "provider": provider, "account": account }
    });
    if bucket
        .put(&key, job.to_string())
        .only_if(create_only())
        .execute()
        .await?
        .is_none()
        && crate::browse_run::object_json::<serde_json::Value>(&bucket, key)
            .await?
            .as_ref()
            != Some(&job)
    {
        return Err(fail("mail ingest job does not match"));
    }
    Ok(())
}

pub(super) async fn read<T: DeserializeOwned>(
    bucket: &Bucket,
    key: String,
    instance: &str,
    run: &str,
    dry_run: bool,
) -> Result<Option<T>> {
    let job = crate::browse_run::object_json::<JobIdentity>(bucket, manifest::job_key(run)).await?;
    if job.is_none_or(|job| job.instance != instance || job.run != run || job.dry_run != dry_run) {
        return Ok(None);
    }
    crate::browse_run::object_json(bucket, key).await
}

/// Parts are create-only. The scheduler stores the new sequence with the source cursor,
/// so a retry reuses every already published part for this source outcome.
pub(super) async fn part(
    env: &Env,
    run: &str,
    progress: &mut Progress,
    mut lines: Vec<ManifestLine>,
) -> Result<Verdict> {
    let bucket = env.bucket("DATA")?;
    let mut line = 0;
    let mut seq = progress.seq;
    let mut recorded_first = None;
    while line < lines.len() {
        let start = line;
        let mut text = String::new();
        while line < lines.len() && line - start < manifest::PART_LINES {
            let entry = manifest::bound_line(&mut lines[line]);
            if entry.is_empty() || entry.len() > manifest::LINE_BYTES {
                return Err(fail("mail ingest manifest line exceeds limit"));
            }
            if text.len() + entry.len() + 1 > manifest::PART_BYTES {
                break;
            }
            text.push_str(&entry);
            text.push('\n');
            line += 1;
        }
        let key = manifest::part_key(run, seq);
        let mut first = (start == 0).then(|| lines[start].clone());
        if bucket
            .put(&key, text)
            .only_if(create_only())
            .execute()
            .await?
            .is_none()
        {
            let existing = bucket
                .get(&key)
                .execute()
                .await?
                .ok_or_else(|| fail("mail ingest part is missing"))?;
            if existing.size() > manifest::PART_BYTES as u64 {
                return Err(fail("mail ingest part exceeds limit"));
            }
            let existing = existing
                .body()
                .ok_or_else(|| fail("mail ingest part has no body"))?
                .text()
                .await?;
            let (prior, bad) = crate::parse_lines(&existing);
            if bad != 0
                || prior.len() != line - start
                || prior
                    .iter()
                    .zip(&lines[start..line])
                    .any(|(left, right)| left.id != right.id || left.sha256 != right.sha256)
            {
                return Err(fail("mail ingest part does not match the pending source"));
            }
            if start == 0 {
                first = prior.into_iter().next();
            }
        }
        if start == 0 {
            recorded_first = first;
        }
        seq += 1;
    }
    let first = recorded_first.ok_or_else(|| fail("empty mail ingest outcome"))?;
    progress.seq = seq;
    if first.verdict == Verdict::Skipped {
        // A batch of folder discovery results has no attachment lines.
        progress.skipped += lines.len() as u64;
    } else {
        progress.attachments += lines.len() as u64 - 1;
    }
    progress.parse_failed += u64::from(first.flags.contains(&Flag::ParseFailed));
    progress.streamed += u64::from(first.flags.contains(&Flag::OversizeStreamed));
    Ok(first.verdict)
}

pub(super) struct State<'a> {
    pub run: &'a str,
    pub dry_run: bool,
    pub started_ms: i64,
    pub updated_ms: i64,
    pub counts: &'a PipelineCounts,
    pub progress: &'a Progress,
    pub outcome: Option<(PipelineOutcome, i64)>,
    pub reason: Option<&'a str>,
    pub folders: serde_json::Value,
}

pub(super) async fn state(env: &Env, state: State<'_>) -> Result<()> {
    let State {
        run,
        dry_run,
        started_ms,
        updated_ms,
        counts,
        progress,
        outcome,
        reason,
        folders,
    } = state;
    let parse_failures = &counts.parse_failures;
    let bucket = env.bucket("DATA")?;
    let counts = Counters {
        listed: counts.examined,
        listed_bytes: counts.bytes_read,
        files: counts.examined,
        members: progress.attachments,
        bytes_read: counts.bytes_read,
        uploaded: counts.stored,
        uploaded_bytes: counts.bytes_written,
        duplicates: counts.duplicates,
        failed: counts.failed,
        skipped: progress.skipped,
        would_upload: if dry_run {
            counts
                .examined
                .saturating_sub(counts.duplicates + counts.failed)
        } else {
            0
        },
        ..Counters::default()
    };
    let mail = json!({
        "messages": counts.files, "attachments": counts.members, "parse_failed": progress.parse_failed,
        "oversize_streamed": progress.streamed, "bytes": counts.bytes_read, "folders": folders,
        "parse_failures": parse_failures,
    });
    let state = match outcome.map(|(outcome, _)| outcome) {
        None => RunState::Running,
        Some(PipelineOutcome::Succeeded) => RunState::Done,
        Some(PipelineOutcome::Failed) => RunState::Failed,
        Some(_) => RunState::Stopped,
    };
    let checkpoint = Checkpoint {
        seq: progress.seq,
        counters: counts.clone(),
        ..Checkpoint::default()
    };
    bucket
        .put(
            manifest::checkpoint_key(run),
            serde_json::to_string(&checkpoint)?,
        )
        .execute()
        .await?;
    let seconds = ((updated_ms - started_ms).max(1) as f64) / 1000.0;
    let status = Status {
        run: run.into(),
        state,
        dry_run,
        started_ms,
        updated_ms,
        read_rate: counts.bytes_read as f64 / seconds,
        counters: counts.clone(),
        eta_s: None,
        last_error: reason.map(str::to_owned),
        timings: None,
        activity: None,
        log: Vec::new(),
    };
    let mut status = serde_json::to_value(status)?;
    status["mail"] = mail.clone();
    bucket
        .put(manifest::status_key(run), status.to_string())
        .execute()
        .await?;
    if let Some((_, finished_ms)) = outcome {
        let report = Report {
            run: run.into(),
            state,
            dry_run,
            counters: counts.clone(),
            started_ms,
            finished_ms,
            flags: vec![
                (Flag::ParseFailed, progress.parse_failed),
                (Flag::OversizeStreamed, progress.streamed),
            ],
            conflicts: Vec::new(),
            failures: Vec::new(),
            not_opened: Vec::new(),
            top_duplicates: Vec::new(),
            files_per_s: counts.files as f64 / seconds,
            bytes_per_s: counts.bytes_read as f64 / seconds,
            continues: None,
            too_large: Vec::new(),
            budget_spent: false,
            timings: None,
            error: reason.map(str::to_owned),
        };
        let mut report = serde_json::to_value(report)?;
        report["mail"] = mail;
        bucket
            .put(manifest::report_key(run), report.to_string())
            .execute()
            .await?;
    }
    Ok(())
}
