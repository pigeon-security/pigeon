//! Mailbox backfills run in bounded alarms on one instance-local Durable Object.

use std::collections::BTreeMap;

use pigeon_core::{crypto, sign};
use pigeon_email::Source;
use pigeon_ingest::{
    audit::{Cleanup, PipelineCounts, PipelineOutcome, PipelineTerminal},
    container_job,
    mail_backfill::{
        self as wire, Command,
        imap::{Folder, FolderCursor, refresh_folders},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Conditional, Env, ListOptions, Request, Response, Result, Storage};

use crate::{
    fail, json_answer,
    mail_backfill_imap::{Failure, Provider, Session},
    mail_backfill_manifest as history,
    mail_backfill_store::{self as sink, ImportError},
    now_ms,
};

#[path = "mail_backfill_transport.rs"]
mod transport;

pub(crate) const JOB: &str = "_mail-backfill-v1";
pub(crate) const INTERNAL_PATH: &str = "/mail-backfill";
const RUN_KEY: &str = "run/";
const MAX_ENTRIES: usize = 256;
const BATCH: usize = 24;
const UID_WINDOW: u32 = 1024;
const MAX_RETRIES: u32 = 8;
const TICK_MS: i64 = 2_000;
const MAX_RUN_MS: i64 = 14 * 24 * 3_600_000;
// Leave room for the scheduler's other fields in its SQLite Durable Object record.
const MAX_FOLDER_STATE_BYTES: usize = 512 * 1024;

#[derive(Deserialize, Serialize)]
struct Run {
    id: String,
    provider: String,
    account: String,
    sealed_password: Option<String>,
    export_prefix: Option<String>,
    dry_run: bool,
    started_ms: i64,
    updated_ms: i64,
    next_ms: i64,
    // Retained only to read checkpoints written by the Inbox-only worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uid_validity: Option<u32>,
    #[serde(default, skip_serializing_if = "is_zero")]
    max_uid: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    last_uid: u32,
    #[serde(default)]
    folders: BTreeMap<String, FolderCursor>,
    #[serde(default)]
    listed_folders: bool,
    #[serde(default)]
    approval_started_ms: Option<i64>,
    #[serde(default)]
    renewals: Vec<String>,
    export_etag: Option<String>,
    export_offset: u64,
    export_last_file: Option<String>,
    expected: Option<u64>,
    counts: PipelineCounts,
    tries: u32,
    reason: Option<String>,
    finished: Option<PipelineTerminal>,
    audit_stored: bool,
    #[serde(default)]
    manifest: history::Progress,
    #[serde(default)]
    transfer: Option<transport::Transfer>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Run {
    fn waiting_for_approval(&self) -> bool {
        self.finished.is_none() && self.reason.as_deref() == Some("run_deadline")
    }

    fn approval_deadline(&self) -> i64 {
        self.approval_started_ms.unwrap_or(self.started_ms) + MAX_RUN_MS
    }

    fn folder_summaries(&self) -> Vec<Value> {
        self.folders
            .values()
            .map(|folder| {
                json!({
                    "mailbox": folder.mailbox, "special_use": folder.special_use,
                    "expected": folder.expected, "counts": folder.counts,
                    "done": folder.done, "skip_reason": folder.skip_reason
                })
            })
            .collect()
    }

    fn migrate_inbox(&mut self) {
        if let Some(uid_validity) = self.uid_validity.take() {
            let mut folder = FolderCursor::new("INBOX".into());
            folder.uid_validity = Some(uid_validity);
            folder.high_uid = std::mem::take(&mut self.max_uid);
            folder.last_uid = std::mem::take(&mut self.last_uid);
            folder.expected = self.expected;
            folder.epoch_examined = self.counts.examined;
            folder.counts = self.counts.clone();
            self.folders.insert("INBOX".into(), folder);
        }
    }

    fn refresh_folders(&mut self, folders: Vec<Folder>) -> bool {
        self.listed_folders = true;
        refresh_folders(&mut self.folders, folders)
    }

    fn key(&self) -> String {
        format!("{RUN_KEY}{}", self.id)
    }

    fn public(&self) -> Value {
        let status = match self.finished.as_ref().map(|terminal| terminal.outcome) {
            Some(PipelineOutcome::Succeeded) => "complete",
            Some(_) if self.counts.examined > self.counts.failed => "incomplete",
            Some(_) => "failed",
            None if self.waiting_for_approval() => "waiting_for_approval",
            None if self.reason.as_deref() == Some("capacity") => "waiting_for_capacity",
            None if self.tries > 0 => "retrying",
            None if self.expected.is_none() && self.counts.examined == 0 => "queued",
            None => "running",
        };
        json!({
            "run": self.id, "provider": self.provider, "account": self.account,
            "state": status, "reason": self.reason, "expected": self.expected, "dry_run": self.dry_run,
            "counts": self.counts, "folders": self.folder_summaries(),
            "started_ms": self.started_ms, "would_store": would_store(self),
            "manifest_parts":self.manifest.seq, "attachments":self.manifest.attachments,
            "updated_ms": self.updated_ms,
            "next_ms": (self.finished.is_none() && !self.waiting_for_approval()).then_some(self.next_ms),
            "finished_ms": self.finished.as_ref().map(|t| t.finished_ms),
            "audit_stored": self.audit_stored,
            "credential_state": if self.sealed_password.is_some() { "available" } else { "released" }
        })
    }

    fn finish(&mut self, outcome: PipelineOutcome, reason: Option<&str>) {
        self.sealed_password = None;
        self.reason = reason.map(str::to_owned);
        self.finished = Some(PipelineTerminal {
            run_id: self.id.clone(),
            started_ms: self.started_ms as u64,
            finished_ms: now_ms().max(self.started_ms) as u64,
            outcome,
            cleanup: Some(Cleanup::Confirmed),
            counts: self.counts.clone(),
            estimated_usd_micros: None,
            reason: None,
        });
    }

    fn complete(&mut self) {
        let mut incomplete = false;
        if self.export_prefix.is_none() {
            self.expected = Some(
                self.folders
                    .values()
                    .filter_map(|folder| folder.expected)
                    .sum(),
            );
            for folder in self.folders.values_mut() {
                if let Some(expected) = folder.expected {
                    let missing = expected.saturating_sub(folder.epoch_examined);
                    folder.counts.failed += missing;
                    self.counts.failed += missing;
                    incomplete |= expected != folder.epoch_examined;
                }
                incomplete |= folder.skip_reason.as_deref() == Some("disappeared");
            }
        } else {
            for folder in self.folders.values_mut() {
                folder.done = true;
            }
        }
        if self.counts.failed > 0 || incomplete {
            self.finish(PipelineOutcome::Failed, Some("snapshot_incomplete"));
        } else if self.export_prefix.is_some() && self.counts.examined == 0 {
            self.finish(PipelineOutcome::Failed, Some("empty_export"));
        } else {
            self.finish(PipelineOutcome::Succeeded, None);
        }
    }
}

async fn runs(storage: &Storage) -> Result<Vec<Run>> {
    let values = storage
        .list_with_options(ListOptions::new().prefix(RUN_KEY))
        .await?;
    values
        .values()
        .into_iter()
        .map(|value| {
            serde_wasm_bindgen::from_value(value?).map_err(|_| fail("invalid mail backfill state"))
        })
        .collect()
}

fn sealing_key(env: &Env) -> Result<[u8; 32]> {
    let secret = env.secret("DATA_KEY")?.to_string();
    Ok(sign::hmac_sha256(
        secret.as_bytes(),
        b"mail-backfill-password-v1",
    ))
}

pub(crate) async fn control(env: &Env, req: &mut Request) -> Result<Response> {
    let Some(signature) = req
        .headers()
        .get(pigeon_ingest::protocol::SIGNATURE_HEADER)?
    else {
        return Response::error("not found", 404);
    };
    let Some(body) = crate::managed_dest::bounded_body(req, 4096).await? else {
        return Response::error("invalid mail backfill request", 400);
    };
    let key = env.secret("DATA_KEY")?.to_string();
    if pigeon_ingest::protocol::verify(
        &signature,
        "POST",
        wire::PATH,
        &body,
        key.as_bytes(),
        now_ms(),
    )
    .is_err()
    {
        return Response::error("not found", 404);
    }
    let Ok(command) = serde_json::from_slice::<Command>(&body) else {
        return Response::error("invalid mail backfill request", 400);
    };
    if command.instance() != env.var("INSTANCE")?.to_string()
        || env
            .var("MAIL_IMPORT_INSTANCE")
            .ok()
            .map(|binding| binding.to_string())
            .as_deref()
            != Some(command.instance())
    {
        return Response::error("mail ingest is unavailable for this space", 409);
    }
    if env.durable_object("INGEST_JOB").is_err() {
        return Response::error(
            "apply the Data plan with its ingest runtime before starting mail ingest",
            409,
        );
    }
    let job = match &command {
        Command::Reparse { run, .. } | Command::ReparseStatus { run, .. } => {
            if !wire::valid_reparse_run(run) {
                return Response::error("invalid mail reparse run", 400);
            }
            run
        }
        _ => JOB,
    };
    crate::to_job(env, job, INTERNAL_PATH, body).await
}

pub(crate) async fn command(env: &Env, storage: Storage, req: &mut Request) -> Result<Response> {
    let Ok(command) = req.json::<Command>().await else {
        return Response::error("invalid mail backfill command", 400);
    };
    match command {
        Command::Reparse { run, after, .. } => {
            crate::mail_reparse::start(storage, run, after).await
        }
        Command::ReparseStatus { run, .. } => crate::mail_reparse::status(storage, &run).await,
        Command::Probe { .. } => {
            if env.bucket("JOBS_AUDIT").is_err() {
                return Response::error(
                    "apply the private Jobs audit bucket binding before starting mail ingest",
                    409,
                );
            }
            json_answer(200, json!({"ready":true}))
        }
        Command::IngestRuns { run, report, .. } => {
            let Some(id) = run else {
                let mut records = runs(&storage).await?;
                records.sort_by_key(|run| run.started_ms);
                return json_answer(
                    200,
                    json!({"runs": records.into_iter().map(|run| json!({
                    "run":run.id, "provider":run.provider, "host":"cloudflare",
                    "kind":"mail", "dry_run":run.dry_run, "started_ms":run.started_ms,
                    "updated_ms":run.updated_ms, "outcome":run.finished.map(|t| t.outcome)
                })).collect::<Vec<_>>() }),
                );
            };
            if !wire::ingest_run_id(&id) {
                return Response::error("invalid mail ingest run", 400);
            }
            let Some(run) = storage.get::<Run>(&format!("{RUN_KEY}{id}")).await? else {
                return Response::error("mail ingest run was not found", 404);
            };
            let bucket = env.bucket("DATA")?;
            let instance = env.var("INSTANCE")?.to_string();
            if report {
                let value = history::read::<Value>(
                    &bucket,
                    pigeon_ingest::manifest::report_key(&id),
                    &instance,
                    &id,
                    run.dry_run,
                )
                .await?;
                json_answer(
                    200,
                    value.unwrap_or_else(|| {
                        json!({"run":id, "report":null,
                    "note":"There is no ingest report for this mail run yet."})
                    }),
                )
            } else {
                let value = history::read::<Value>(
                    &bucket,
                    pigeon_ingest::manifest::status_key(&id),
                    &instance,
                    &id,
                    run.dry_run,
                )
                .await?;
                json_answer(
                    200,
                    json!({"kind":"mail", "run":run.public(), "status":value}),
                )
            }
        }
        Command::Accounts { .. } => {
            let mut latest = std::collections::BTreeMap::new();
            let mut records = runs(&storage).await?;
            records.sort_by_key(|run| run.started_ms);
            for run in records {
                latest.insert(
                    (run.provider.clone(), run.account.to_ascii_lowercase()),
                    run.public(),
                );
            }
            json_answer(
                200,
                json!({"accounts":latest.into_values().collect::<Vec<_>>()}),
            )
        }
        Command::Start {
            run,
            provider,
            account,
            password,
            export_prefix,
            dry_run,
            ..
        } => {
            if !container_job::valid_run(&run)
                || !wire::valid_input(
                    &provider,
                    &account,
                    password.as_deref(),
                    export_prefix.as_deref(),
                )
            {
                return Response::error("invalid mail backfill input", 400);
            }
            if env.bucket("JOBS_AUDIT").is_err() {
                return Response::error(
                    "apply the private Jobs audit bucket binding before starting mail ingest",
                    409,
                );
            }
            let key = format!("{RUN_KEY}{run}");
            if let Some(prior) = storage.get::<Run>(&key).await? {
                if prior.account != account
                    || prior.provider != provider
                    || prior.export_prefix != export_prefix
                    || prior.dry_run != dry_run
                {
                    return Response::error("approval already belongs to a different run", 409);
                }
                if !prior.waiting_for_approval()
                    && (prior.finished.is_none() || !prior.audit_stored)
                {
                    arm_start(&storage, now_ms()).await?;
                }
                return json_answer(200, prior.public());
            }
            let sealed_password = match &password {
                Some(password) => Some(
                    crypto::seal(&sealing_key(env)?, password.as_bytes(), run.as_bytes()).await?,
                ),
                None => None,
            };
            let records = runs(&storage).await?;
            let same_source = |entry: &Run| {
                entry.provider == provider && entry.account.eq_ignore_ascii_case(&account)
            };
            if let Some(prior) = records.iter().find(|prior| prior.renewals.contains(&run)) {
                if !same_source(prior)
                    || prior.export_prefix != export_prefix
                    || prior.dry_run != dry_run
                {
                    return Response::error("approval already belongs to a different run", 409);
                }
                return json_answer(200, prior.public());
            }
            if let Some(prior) = records
                .iter()
                .find(|entry| entry.finished.is_none() && same_source(entry))
            {
                if !prior.waiting_for_approval()
                    || prior.export_prefix != export_prefix
                    || prior.dry_run != dry_run
                {
                    return Response::error("an active run already exists for this account", 409);
                }
                // Password sealing is tied to the original run id. Retry the storage
                // check after encryption so two approvals cannot replace each other.
                let sealed = match password {
                    Some(password) => Some(
                        crypto::seal(&sealing_key(env)?, password.as_bytes(), prior.id.as_bytes())
                            .await?,
                    ),
                    None => None,
                };
                let Some(current) = storage.get::<Run>(&prior.key()).await? else {
                    return Response::error("the saved run is unavailable", 409);
                };
                if current.renewals.contains(&run) {
                    return json_answer(200, current.public());
                }
                if !current.waiting_for_approval() {
                    return Response::error("the run has already been renewed", 409);
                }
                let mut prior = current;
                let now = now_ms();
                prior.renewals.push(run);
                prior.sealed_password = sealed;
                prior.approval_started_ms = Some(now);
                prior.updated_ms = now;
                prior.next_ms = now;
                prior.reason = None;
                prior.tries = 0;
                storage.put(&prior.key(), &prior).await?;
                arm_start(&storage, now).await?;
                return json_answer(200, prior.public());
            }
            if records.len() >= MAX_ENTRIES {
                return Response::error("the mail backfill registry is full", 409);
            }
            let now = now_ms();
            let run = Run {
                id: run,
                provider,
                account,
                sealed_password,
                export_prefix,
                dry_run,
                started_ms: now,
                updated_ms: now,
                next_ms: now,
                uid_validity: None,
                max_uid: 0,
                last_uid: 0,
                folders: BTreeMap::new(),
                listed_folders: false,
                approval_started_ms: None,
                renewals: Vec::new(),
                export_etag: None,
                export_offset: 0,
                export_last_file: None,
                expected: None,
                counts: PipelineCounts::default(),
                tries: 0,
                reason: None,
                finished: None,
                audit_stored: false,
                manifest: history::Progress::default(),
                transfer: None,
            };
            arm_start(&storage, now).await?;
            storage.put(&key, &run).await?;
            json_answer(202, run.public())
        }
    }
}

async fn arm_start(storage: &Storage, now: i64) -> Result<()> {
    if storage
        .get_alarm()
        .await?
        .is_none_or(|time| time > now + TICK_MS)
    {
        storage
            .set_alarm(std::time::Duration::from_millis(TICK_MS as u64))
            .await?;
    }
    Ok(())
}

enum BatchError {
    Retry(&'static str),
    Throttle,
    Capacity,
    Stop(&'static str),
    Message(&'static str),
}

fn provider_error(error: Failure) -> BatchError {
    match error {
        Failure::Auth => BatchError::Stop("credentials_rejected"),
        Failure::Throttled => BatchError::Throttle,
        Failure::Disappeared => BatchError::Message("message_disappeared"),
        Failure::MailboxUnavailable => BatchError::Retry("mailbox_unavailable"),
        Failure::Protocol => BatchError::Stop("imap_protocol"),
        Failure::Transient => BatchError::Retry("provider_unavailable"),
    }
}

impl From<ImportError> for BatchError {
    fn from(error: ImportError) -> Self {
        match error {
            ImportError::Capacity => Self::Capacity,
            ImportError::Transient => Self::Retry("data_unavailable"),
        }
    }
}

async fn persist(storage: &Storage, run: &Run) -> std::result::Result<(), BatchError> {
    storage
        .put(&run.key(), run)
        .await
        .map_err(|_| BatchError::Retry("checkpoint_unavailable"))
}

async fn account_import(
    env: &Env,
    run: &mut Run,
    source: &Source,
    receipt: crate::mail::Imported,
    size: u64,
) -> std::result::Result<(), BatchError> {
    let origin = history::origin(&run.provider, source, size)
        .ok_or(BatchError::Stop("invalid_mail_origin"))?;
    let streamed = size > 25 * 1024 * 1024;
    let lines = history::success(origin, now_ms(), run.dry_run, &receipt, streamed);
    let verdict = history::part(env, &run.id, &mut run.manifest, lines)
        .await
        .map_err(|_| BatchError::Retry("manifest_unavailable"))?;
    run.counts.bytes_read += size;
    run.counts.bytes_written += receipt.bytes_written;
    if let Some(reason) = receipt.parse_failure {
        run.counts.record_parse_failure(reason);
    }
    run.counts.examined += 1;
    if verdict == pigeon_ingest::decide::Verdict::Duplicate {
        run.counts.duplicates += 1;
    } else if !run.dry_run {
        run.counts.stored += 1;
    }
    run.tries = 0;
    run.reason = None;
    Ok(())
}

async fn imap_batch(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
) -> std::result::Result<bool, BatchError> {
    let provider =
        Provider::parse(&run.provider).ok_or(BatchError::Stop("unsupported_provider"))?;
    let sealed = run
        .sealed_password
        .as_deref()
        .ok_or(BatchError::Stop("credential_missing"))?;
    let key = sealing_key(env).map_err(|_| BatchError::Stop("credential_unavailable"))?;
    let raw = crypto::open(&key, sealed, run.id.as_bytes())
        .await
        .map_err(|_| BatchError::Stop("credential_unavailable"))?;
    let password =
        std::str::from_utf8(&raw).map_err(|_| BatchError::Stop("credential_unavailable"))?;
    let mut session = Session::open(provider, &run.account, password)
        .await
        .map_err(provider_error)?;
    let result = imap_messages(env, storage, run, &mut session, provider).await;
    session.close().await;
    result
}

async fn imap_messages(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
    session: &mut Session,
    provider: Provider,
) -> std::result::Result<bool, BatchError> {
    run.migrate_inbox();
    if !run.listed_folders {
        discover_folders(env, storage, run, session).await?;
        return Ok(false);
    }
    if !flush_folder_skips(env, storage, run).await? {
        return Ok(false);
    }
    let pending = run.folders.iter().find(|(_, folder)| !folder.done);
    let Some((mailbox_raw, folder)) = pending else {
        if run.transfer.is_some() && !transport::discard(env, storage, run).await? {
            return Ok(false);
        }
        // A final discovery pass accounts for changes since the initial snapshot.
        return discover_folders(env, storage, run, session).await;
    };
    let mailbox_raw = mailbox_raw.clone();
    let mailbox = folder.mailbox.clone();
    let special_use = folder.special_use.clone();
    let snapshot = match session.snapshot(&mailbox_raw).await {
        Ok(snapshot) => snapshot,
        Err(Failure::MailboxUnavailable) => {
            let all_done = discover_folders(env, storage, run, session).await?;
            if run.folders[&mailbox_raw].done {
                return Ok(all_done);
            }
            return Err(BatchError::Retry("mailbox_unavailable"));
        }
        Err(error) => return Err(provider_error(error)),
    };
    let folder = run.folders.get_mut(&mailbox_raw).unwrap();
    if folder.observe(snapshot) {
        run.expected = Some(
            run.folders
                .values()
                .filter_map(|folder| folder.expected)
                .sum(),
        );
        persist(storage, run).await?;
    }
    let folder = &run.folders[&mailbox_raw];
    let low = folder.last_uid;
    let high = folder.high_uid.min(low.saturating_add(UID_WINDOW));
    let mut uids = if high > low {
        session
            .search(low + 1, high)
            .await
            .map_err(provider_error)?
    } else {
        Vec::new()
    };
    if let Some(uid) = transport::pending_uid(run, &mailbox_raw, snapshot.uid_validity)
        && uid > low
        && uid <= high
        && let Err(index) = uids.binary_search(&uid)
    {
        uids.insert(index, uid);
    }
    let batch_deadline = now_ms() + 30_000;
    let mut consumed = 0;
    for uid in uids.iter().take(BATCH).copied() {
        let counts_before = run.counts.clone();
        let source = Source::Imap {
            server: provider.host().into(),
            account: run.account.clone(),
            mailbox: mailbox.clone(),
            mailbox_raw: (mailbox_raw != mailbox).then(|| mailbox_raw.clone()),
            special_use: special_use.clone(),
            uid_validity: snapshot.uid_validity,
            uid,
        };
        let result = transport::advance(
            env,
            storage,
            run,
            &source,
            transport::Input::Imap { session, uid },
            batch_deadline,
        )
        .await;
        match result {
            Ok(Some((receipt, size))) => account_import(env, run, &source, receipt, size).await?,
            Ok(None) => return Ok(false),
            Err(BatchError::Message(reason)) => {
                if !transport::finish_failure(env, storage, run, reason).await? {
                    return Ok(false);
                }
                let folder_id = pigeon_ingest::datastore::sha256_hex(mailbox_raw.as_bytes());
                let position = format!("{folder_id}/{}/{uid}", snapshot.uid_validity);
                remember_failure(storage, run, &position, reason).await?;
                manifest_failure(env, run, &source, reason).await?;
                run.counts.examined += 1;
                run.counts.failed += 1;
                run.reason = Some(reason.into());
            }
            Err(error) => return Err(error),
        }
        run.transfer = None;
        consumed += 1;
        let folder = run.folders.get_mut(&mailbox_raw).unwrap();
        folder.record_delta(&counts_before, &run.counts);
        folder.last_uid = uid;
        persist(storage, run).await?;
        if now_ms() >= batch_deadline {
            break;
        }
    }
    if uids.len() == consumed {
        let folder = run.folders.get_mut(&mailbox_raw).unwrap();
        folder.last_uid = high;
        folder.done = high >= folder.high_uid;
        persist(storage, run).await?;
    }
    Ok(false)
}

async fn discover_folders(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
    session: &mut Session,
) -> std::result::Result<bool, BatchError> {
    let folders = session.folders().await.map_err(provider_error)?;
    let old = run.folders.clone();
    let complete = run.refresh_folders(folders);
    if serde_json::to_vec(&run.folders)
        .map_err(|_| BatchError::Stop("invalid_folder_state"))?
        .len()
        > MAX_FOLDER_STATE_BYTES
    {
        run.folders = old;
        return Err(BatchError::Stop("folder_state_limit"));
    }
    persist(storage, run).await?;
    Ok(flush_folder_skips(env, storage, run).await? && complete)
}

async fn flush_folder_skips(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
) -> std::result::Result<bool, BatchError> {
    const FOLDER_BATCH: usize = 16;
    let pending: Vec<_> = run
        .folders
        .iter()
        .filter(|(_, folder)| folder.skip_reason != folder.manifest_skip_reason)
        .take(FOLDER_BATCH + 1)
        .collect();
    let complete = pending.len() <= FOLDER_BATCH;
    let mut lines = Vec::new();
    let mut recorded = Vec::new();
    let at_ms = now_ms();
    for (raw, folder) in pending.into_iter().take(FOLDER_BATCH) {
        if let Some(reason) = folder.skip_reason.as_deref() {
            lines.push(history::skipped_folder(
                &run.provider,
                &run.account,
                &folder.mailbox,
                raw,
                folder.special_use.clone(),
                at_ms,
                reason,
            ));
        }
        recorded.push(raw.clone());
    }
    if !lines.is_empty() {
        history::part(env, &run.id, &mut run.manifest, lines)
            .await
            .map_err(|_| BatchError::Retry("manifest_unavailable"))?;
    }
    if !recorded.is_empty() {
        for raw in recorded {
            let folder = run.folders.get_mut(&raw).unwrap();
            folder.manifest_skip_reason.clone_from(&folder.skip_reason);
        }
        persist(storage, run).await?;
    }
    Ok(complete)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportEntry {
    file: String,
    sha256: String,
    #[serde(default)]
    mailbox: Option<String>,
}

impl ExportEntry {
    fn mailbox(&self) -> &str {
        self.mailbox.as_deref().unwrap_or("INBOX")
    }
}

async fn export_batch(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
) -> std::result::Result<bool, BatchError> {
    use worker::Range;

    const PAGE_BYTES: u64 = 128 * 1024;
    const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

    let prefix = run
        .export_prefix
        .clone()
        .ok_or(BatchError::Stop("missing_export"))?;
    let export_id = wire::export_id(&prefix).ok_or(BatchError::Stop("invalid_export"))?;
    let data = env
        .bucket("DATA")
        .map_err(|_| BatchError::Stop("data_bucket_missing"))?;
    let manifest_key = format!("{prefix}manifest.jsonl");
    let manifest = data
        .head(&manifest_key)
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?
        .ok_or(BatchError::Stop("export_manifest_missing"))?;
    let etag = manifest.etag();
    if manifest.uploaded().as_millis() > run.started_ms as u64
        || run
            .export_etag
            .as_ref()
            .is_some_and(|previous| previous != &etag)
    {
        return Err(BatchError::Stop("export_manifest_changed"));
    }
    if manifest.size() > MAX_MANIFEST || run.export_offset > manifest.size() {
        return Err(BatchError::Stop("invalid_export_manifest"));
    }
    if run.export_etag.is_none() {
        run.export_etag = Some(etag.clone());
        persist(storage, run).await?;
    }
    let remaining = manifest.size() - run.export_offset;
    if remaining == 0 {
        return Ok(true);
    }
    let length = remaining.min(PAGE_BYTES);
    let page = data
        .get(&manifest_key)
        .only_if(Conditional {
            etag_matches: Some(etag),
            ..Default::default()
        })
        .range(Range::OffsetWithLength {
            offset: run.export_offset,
            length,
        })
        .execute()
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?;
    let body = page
        .as_ref()
        .and_then(|object| object.body())
        .ok_or(BatchError::Stop("export_manifest_changed"))?;
    let bytes = body
        .bytes()
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?;
    if bytes.len() as u64 != length {
        return Err(BatchError::Retry("export_unavailable"));
    }
    let deadline = now_ms() + 30_000;
    let mut consumed = 0;
    for line in bytes.split_inclusive(|&byte| byte == b'\n').take(BATCH) {
        if !line.ends_with(b"\n") {
            break;
        }
        let entry: ExportEntry = serde_json::from_slice(line)
            .map_err(|_| BatchError::Stop("invalid_export_manifest"))?;
        if !valid_export_entry(&entry, run.export_last_file.as_deref()) {
            return Err(BatchError::Stop("invalid_export_manifest"));
        }
        track_export_folder(run, entry.mailbox())?;
        let counts_before = run.counts.clone();
        let source = Source::ProtonExport {
            account: run.account.clone(),
            export_id: export_id.into(),
            entry: entry.file.clone(),
            mailbox: entry.mailbox.clone(),
        };
        let outcome = transport::advance(
            env,
            storage,
            run,
            &source,
            transport::Input::Export {
                data: &data,
                key: format!("{prefix}{}", entry.file),
                sha256: &entry.sha256,
            },
            deadline,
        )
        .await;
        match outcome {
            Ok(Some((receipt, size))) => account_import(env, run, &source, receipt, size).await?,
            Ok(None) => return Ok(false),
            Err(BatchError::Message(reason)) => {
                if !transport::finish_failure(env, storage, run, reason).await? {
                    return Ok(false);
                }
                remember_failure(storage, run, &run.export_offset.to_string(), reason).await?;
                manifest_failure(env, run, &source, reason).await?;
                run.counts.examined += 1;
                run.counts.failed += 1;
            }
            Err(error) => return Err(error),
        }
        run.transfer = None;
        let folder = run.folders.get_mut(entry.mailbox()).unwrap();
        folder.record_delta(&counts_before, &run.counts);
        consumed += line.len();
        run.export_offset += line.len() as u64;
        run.export_last_file = Some(entry.file);
        persist(storage, run).await?;
        if now_ms() >= deadline {
            break;
        }
    }
    if consumed == 0 {
        return Err(BatchError::Stop("invalid_export_manifest"));
    }
    Ok(run.export_offset == manifest.size())
}

fn track_export_folder(run: &mut Run, mailbox: &str) -> std::result::Result<(), BatchError> {
    if run.folders.contains_key(mailbox) {
        return Ok(());
    }
    run.folders
        .insert(mailbox.into(), FolderCursor::new(mailbox.into()));
    if serde_json::to_vec(&run.folders)
        .map_err(|_| BatchError::Stop("invalid_folder_state"))?
        .len()
        > MAX_FOLDER_STATE_BYTES
    {
        run.folders.remove(mailbox);
        return Err(BatchError::Stop("folder_state_limit"));
    }
    Ok(())
}

fn valid_export_entry(entry: &ExportEntry, previous: Option<&str>) -> bool {
    entry.file.len() <= 512
        && entry.file.to_ascii_lowercase().ends_with(".eml")
        && entry.file.chars().all(|character| !character.is_control())
        && !entry.file.contains('\\')
        && entry
            .file
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
        && previous.is_none_or(|previous| previous < entry.file.as_str())
        && !entry.mailbox().is_empty()
        && entry.mailbox().len() <= 1024
        && !entry.mailbox().chars().any(char::is_control)
        && entry.sha256.len() == 64
        && entry
            .sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn manifest_failure(
    env: &Env,
    run: &mut Run,
    source: &Source,
    reason: &str,
) -> std::result::Result<(), BatchError> {
    let origin =
        history::origin(&run.provider, source, 0).ok_or(BatchError::Stop("invalid_mail_origin"))?;
    let line = history::failure(origin, now_ms(), reason);
    history::part(env, &run.id, &mut run.manifest, vec![line])
        .await
        .map_err(|_| BatchError::Retry("manifest_unavailable"))?;
    Ok(())
}

async fn remember_failure(
    storage: &Storage,
    run: &Run,
    position: &str,
    reason: &'static str,
) -> std::result::Result<(), BatchError> {
    storage
        .put(&format!("unresolved/{}/{position}", run.id), reason)
        .await
        .map_err(|_| BatchError::Retry("checkpoint_unavailable"))
}

fn would_store(run: &Run) -> Option<u64> {
    run.dry_run.then(|| {
        run.counts
            .examined
            .saturating_sub(run.counts.failed + run.counts.duplicates)
    })
}

fn cooldown_key(run: &Run) -> String {
    let account = run.account.to_ascii_lowercase();
    let account_id = pigeon_ingest::datastore::sha256_hex(account.as_bytes());
    format!("cooldown/{}/{account_id}", run.provider)
}

fn retry_ms(tries: u32, throttled: bool) -> i64 {
    let base = if throttled { 120_000_i64 } else { 5_000 };
    let delay = (base << tries.saturating_sub(1).min(10)).min(3_600_000);
    let fraction = worker::js_sys::Math::random();
    delay / 2 + (fraction * (delay / 2) as f64) as i64
}

async fn batch(
    env: &Env,
    storage: &Storage,
    run: &mut Run,
) -> std::result::Result<bool, BatchError> {
    if !run.dry_run {
        sink::check_capacity(env).await?;
    }
    if run.export_prefix.is_some() {
        export_batch(env, storage, run).await
    } else {
        imap_batch(env, storage, run).await
    }
}

async fn ingest_history(env: &Env, run: &Run) -> Result<()> {
    history::state(
        env,
        history::State {
            run: &run.id,
            dry_run: run.dry_run,
            started_ms: run.started_ms,
            updated_ms: run.updated_ms,
            counts: &run.counts,
            progress: &run.manifest,
            outcome: run
                .finished
                .as_ref()
                .map(|t| (t.outcome, t.finished_ms as i64)),
            reason: run.reason.as_deref(),
            folders: json!(run.folder_summaries()),
        },
    )
    .await
}

async fn publish(env: &Env, run: &Run) -> Result<()> {
    let Some(terminal) = &run.finished else {
        return Ok(());
    };
    ingest_history(env, run).await?;
    sink::audit(env, &env.var("INSTANCE")?.to_string(), terminal).await
}

async fn publish_progress(env: &Env, run: &Run) -> Result<()> {
    let instance = env.var("INSTANCE")?.to_string().replace('/', "%2F");
    let key = format!(
        "audit/v1/instances/{instance}/jobs/email-ingest/{}/progress.json",
        run.id
    );
    let progress = json!({
        "schema_version":1, "run_id":run.id, "provider":run.provider, "dry_run":run.dry_run,
        "updated_ms":run.updated_ms, "counts":run.counts, "expected":run.expected, "would_store":would_store(run),
        "folders":run.folder_summaries(),
        "reason":run.reason, "consecutive_retries":run.tries, "terminal":run.finished.is_some()
    });
    env.bucket("JOBS_AUDIT")?
        .put(key, progress.to_string())
        .execute()
        .await?;
    Ok(())
}

async fn advance(env: &Env, storage: &Storage, run: &mut Run) -> Result<()> {
    let now = now_ms();
    history::job(env, &run.id, &run.provider, &run.account, run.dry_run).await?;
    if run.finished.is_none() {
        if now >= run.approval_deadline() {
            run.reason = Some("run_deadline".into());
            run.sealed_password = None;
        } else {
            match batch(env, storage, run).await {
                Ok(true) => run.complete(),
                Ok(false) => {
                    run.tries = 0;
                    run.reason = None;
                    run.next_ms = now_ms() + TICK_MS;
                }
                Err(BatchError::Stop(reason) | BatchError::Message(reason)) => {
                    run.finish(PipelineOutcome::Failed, Some(reason));
                }
                Err(BatchError::Capacity) => {
                    run.reason = Some("capacity".into());
                    run.next_ms = now_ms() + 30 * 60_000;
                }
                Err(error @ (BatchError::Retry(_) | BatchError::Throttle)) => {
                    let reason = match error {
                        BatchError::Retry(reason) => reason,
                        _ => "provider_throttled",
                    };
                    run.tries = run.tries.saturating_add(1);
                    let throttled = matches!(error, BatchError::Throttle);
                    let delay = retry_ms(run.tries, throttled);
                    run.next_ms = now_ms() + delay;
                    run.reason = Some(reason.into());
                    if matches!(error, BatchError::Throttle) {
                        storage.put(&cooldown_key(run), run.next_ms).await?;
                    }
                    if !throttled && run.tries >= MAX_RETRIES {
                        run.finish(PipelineOutcome::Failed, Some(reason));
                    }
                }
            }
        }
        run.updated_ms = now_ms();
        storage.put(&run.key(), &*run).await?;
        let _ = publish_progress(env, run).await;
        if run.finished.is_none() {
            let _ = ingest_history(env, run).await;
        }
    }
    if run.finished.is_some() && run.transfer.is_some() {
        match transport::discard(env, storage, run).await {
            Ok(true) => (),
            Ok(false) | Err(_) => {
                run.next_ms = now_ms() + TICK_MS;
                storage.put(&run.key(), &*run).await?;
                return Ok(());
            }
        }
    }
    if run.finished.is_some() && !run.audit_stored {
        run.audit_stored = publish(env, run).await.is_ok();
        if !run.audit_stored {
            run.next_ms = now_ms() + 60_000;
        }
        storage.put(&run.key(), &*run).await?;
    }
    Ok(())
}

pub(crate) async fn alarm(env: &Env, storage: Storage) -> Result<()> {
    let mut pending = runs(&storage).await?;
    pending
        .retain(|run| !run.waiting_for_approval() && (run.finished.is_none() || !run.audit_stored));
    if pending.is_empty() {
        return Ok(());
    }

    // Arm recovery before awaiting a provider or writing payloads. Every saved checkpoint
    // can replay the immediately preceding message through the immutable data sink.
    storage
        .set_alarm(std::time::Duration::from_secs(120))
        .await?;
    let now = now_ms();
    let mut next = now + 2 * 60_000;
    let mut chosen = None;
    pending.sort_by_key(|run| (run.next_ms, run.started_ms));
    for (index, run) in pending.iter().enumerate() {
        let cooldown: Option<i64> = storage.get(&cooldown_key(run)).await?;
        let due = if run.finished.is_some() {
            run.next_ms
        } else {
            run.next_ms
                .max(cooldown.unwrap_or(0))
                .min(run.approval_deadline())
        };
        if due <= now && chosen.is_none() {
            chosen = Some(index);
        } else {
            next = next.min(due);
        }
    }
    if let Some(index) = chosen {
        let run = &mut pending[index];
        advance(env, &storage, run).await?;
        if !run.waiting_for_approval() && (run.finished.is_none() || !run.audit_stored) {
            next = next.min(run.next_ms);
        } else if pending.len() == 1 {
            // A request may have queued while the alarm was awaiting IMAP; let the recovery
            // alarm check its separately stored run rather than deleting the alarm here.
            return Ok(());
        }
    }
    // A start request may have moved the alarm earlier while this run awaited its provider.
    if let Some(armed) = storage.get_alarm().await? {
        next = next.min(armed);
    }
    let delay = (next - now_ms()).max(TICK_MS);
    storage
        .set_alarm(std::time::Duration::from_millis(delay as u64))
        .await
}
