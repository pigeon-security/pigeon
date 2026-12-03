//! Mailbox backfills run in bounded alarms on one instance-local Durable Object.

use pigeon_core::{crypto, sign};
use pigeon_email::Source;
use pigeon_ingest::{
    audit::{Cleanup, PipelineCounts, PipelineOutcome, PipelineTerminal},
    container_job,
    mail_backfill::{self as wire, Command},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Conditional, Env, ListOptions, Request, Response, Result, Storage};

use crate::{
    fail, json_answer,
    mail_backfill_imap::{Failure, Provider, Session},
    mail_backfill_store::{self as sink, ImportError},
    now_ms,
};

pub(crate) const JOB: &str = "_mail-backfill-v1";
pub(crate) const INTERNAL_PATH: &str = "/mail-backfill";
const RUN_KEY: &str = "run/";
const MAX_ENTRIES: usize = 256;
const BATCH: usize = 24;
const UID_WINDOW: u32 = 1024;
const MAX_RETRIES: u32 = 8;
const TICK_MS: i64 = 2_000;
const MAX_RUN_MS: i64 = 14 * 24 * 3_600_000;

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
    uid_validity: Option<u32>,
    max_uid: u32,
    last_uid: u32,
    export_etag: Option<String>,
    export_offset: u64,
    export_last_file: Option<String>,
    expected: Option<u64>,
    counts: PipelineCounts,
    tries: u32,
    reason: Option<String>,
    finished: Option<PipelineTerminal>,
    audit_stored: bool,
}

impl Run {
    fn key(&self) -> String {
        format!("{RUN_KEY}{}", self.id)
    }

    fn public(&self) -> Value {
        let status = match self.finished.as_ref().map(|terminal| terminal.outcome) {
            Some(PipelineOutcome::Succeeded) => "complete",
            Some(_) if self.counts.examined > self.counts.failed => "incomplete",
            Some(_) => "failed",
            None if self.reason.as_deref() == Some("capacity") => "waiting_for_capacity",
            None if self.tries > 0 => "retrying",
            None if self.expected.is_none() && self.counts.examined == 0 => "queued",
            None => "running",
        };
        json!({
            "run": self.id, "provider": self.provider, "account": self.account,
            "state": status, "reason": self.reason, "expected": self.expected, "dry_run": self.dry_run,
            "counts": self.counts, "started_ms": self.started_ms, "would_store": would_store(self),
            "updated_ms": self.updated_ms,
            "next_ms": self.finished.is_none().then_some(self.next_ms),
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
        });
    }

    fn complete(&mut self) {
        let missing = self
            .expected
            .unwrap_or(self.counts.examined)
            .saturating_sub(self.counts.examined);
        self.counts.failed += missing;
        if self.counts.failed > 0
            || self
                .expected
                .is_some_and(|expected| expected != self.counts.examined)
        {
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
    crate::to_job(env, JOB, INTERNAL_PATH, body).await
}

pub(crate) async fn command(env: &Env, storage: Storage, req: &mut Request) -> Result<Response> {
    let Ok(command) = req.json::<Command>().await else {
        return Response::error("invalid mail backfill command", 400);
    };
    match command {
        Command::Probe { .. } => {
            if env.bucket("JOBS_AUDIT").is_err() {
                return Response::error(
                    "apply the private Jobs audit bucket binding before starting mail ingest",
                    409,
                );
            }
            json_answer(200, json!({"ready":true}))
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
                if prior.finished.is_none() || !prior.audit_stored {
                    arm_start(&storage, now_ms()).await?;
                }
                return json_answer(200, prior.public());
            }
            let sealed_password = match password {
                Some(password) => Some(
                    crypto::seal(&sealing_key(env)?, password.as_bytes(), run.as_bytes()).await?,
                ),
                None => None,
            };
            let records = runs(&storage).await?;
            if records.iter().any(|entry| {
                entry.finished.is_none()
                    && entry.provider == provider
                    && entry.account.eq_ignore_ascii_case(&account)
            }) {
                return Response::error("an active run already exists for this account", 409);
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
                export_etag: None,
                export_offset: 0,
                export_last_file: None,
                expected: None,
                counts: PipelineCounts::default(),
                tries: 0,
                reason: None,
                finished: None,
                audit_stored: false,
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
        Failure::Oversize => BatchError::Message("message_too_large"),
        Failure::Disappeared => BatchError::Message("message_disappeared"),
        Failure::Protocol => BatchError::Stop("imap_protocol"),
        Failure::Transient => BatchError::Retry("provider_unavailable"),
    }
}

impl From<ImportError> for BatchError {
    fn from(error: ImportError) -> Self {
        match error {
            ImportError::Capacity => Self::Capacity,
            ImportError::Invalid => Self::Message("invalid_message"),
            ImportError::TooLarge => Self::Message("message_too_large"),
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

async fn import(
    env: &Env,
    run: &mut Run,
    source: Source,
    raw: &[u8],
) -> std::result::Result<(), BatchError> {
    let receipt = if run.dry_run {
        sink::dry_run(env, raw, source).await?
    } else {
        sink::ingest(env, raw, source).await?
    };
    run.counts.bytes_read += raw.len() as u64;
    run.counts.bytes_written += receipt.bytes_written;
    if !receipt.parsed {
        return Err(BatchError::Message("mime_parse_failed"));
    }
    run.counts.examined += 1;
    if receipt.duplicate {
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
    let snapshot = session.snapshot().await.map_err(provider_error)?;
    match run.uid_validity {
        Some(validity) if validity != snapshot.uid_validity => {
            return Err(BatchError::Stop("uidvalidity_changed"));
        }
        None => {
            run.uid_validity = Some(snapshot.uid_validity);
            run.max_uid = snapshot.high_uid;
            run.expected = Some(snapshot.messages.into());
            persist(storage, run).await?;
        }
        _ => {}
    }
    if run.last_uid >= run.max_uid {
        return Ok(true);
    }
    let high = run.max_uid.min(run.last_uid.saturating_add(UID_WINDOW));
    let uids = session
        .search(run.last_uid + 1, high)
        .await
        .map_err(provider_error)?;
    let batch_deadline = now_ms() + 30_000;
    let mut consumed = 0;
    for uid in uids.iter().take(BATCH).copied() {
        let result = match session.fetch(uid).await {
            Ok(raw) => {
                import(
                    env,
                    run,
                    Source::Imap {
                        server: provider.host().into(),
                        account: run.account.clone(),
                        mailbox: "INBOX".into(),
                        uid_validity: snapshot.uid_validity,
                        uid,
                    },
                    &raw,
                )
                .await
            }
            Err(error) => Err(provider_error(error)),
        };
        match result {
            Err(BatchError::Message(reason)) => {
                remember_failure(storage, run, uid.into(), reason).await?;
                run.counts.examined += 1;
                run.counts.failed += 1;
                run.reason = Some(reason.into());
            }
            result => result?,
        }
        consumed += 1;
        run.last_uid = uid;
        persist(storage, run).await?;
        if now_ms() >= batch_deadline {
            break;
        }
    }
    if uids.len() == consumed {
        run.last_uid = high;
        persist(storage, run).await?;
    }
    Ok(run.last_uid >= run.max_uid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportEntry {
    file: String,
    sha256: String,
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
        let outcome = import_export(env, run, &data, export_id, &prefix, &entry).await;
        match outcome {
            Err(BatchError::Message(reason)) => {
                remember_failure(storage, run, run.export_offset, reason).await?;
                run.counts.examined += 1;
                run.counts.failed += 1;
            }
            result => result?,
        }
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

fn valid_export_entry(entry: &ExportEntry, previous: Option<&str>) -> bool {
    entry.file.len() <= 512
        && entry.file.to_ascii_lowercase().ends_with(".eml")
        && entry
            .file
            .bytes()
            .all(|b| b.is_ascii_graphic() || b == b' ')
        && !entry.file.contains('\\')
        && entry
            .file
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
        && previous.is_none_or(|previous| previous < entry.file.as_str())
        && entry.sha256.len() == 64
        && entry
            .sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn import_export(
    env: &Env,
    run: &mut Run,
    bucket: &worker::Bucket,
    export_id: &str,
    prefix: &str,
    entry: &ExportEntry,
) -> std::result::Result<(), BatchError> {
    use sha2::{Digest, Sha256};

    let key = format!("{prefix}{}", entry.file);
    let meta = bucket
        .head(&key)
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?
        .ok_or(BatchError::Message("export_file_missing"))?;
    if meta.size() > pigeon_ingest::datastore::MAX_MESSAGE {
        return Err(BatchError::Message("message_too_large"));
    }
    let object = bucket
        .get(&key)
        .only_if(Conditional {
            etag_matches: Some(meta.etag()),
            ..Default::default()
        })
        .execute()
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?;
    let body = object
        .as_ref()
        .and_then(|object| object.body())
        .ok_or(BatchError::Message("export_file_changed"))?;
    let raw = body
        .bytes()
        .await
        .map_err(|_| BatchError::Retry("export_unavailable"))?;
    if sign::hex(&Sha256::digest(&raw)) != entry.sha256 {
        return Err(BatchError::Message("export_file_changed"));
    }
    import(
        env,
        run,
        Source::ProtonExport {
            account: run.account.clone(),
            export_id: export_id.into(),
            entry: entry.file.clone(),
        },
        &raw,
    )
    .await
}

async fn remember_failure(
    storage: &Storage,
    run: &Run,
    position: u64,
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

async fn publish(env: &Env, run: &Run) -> Result<()> {
    let Some(terminal) = &run.finished else {
        return Ok(());
    };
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
    if run.finished.is_none() {
        if now.saturating_sub(run.started_ms) >= MAX_RUN_MS {
            run.finish(PipelineOutcome::TimedOut, Some("run_deadline"));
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
                        storage
                            .put(&format!("cooldown/{}", run.provider), run.next_ms)
                            .await?;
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
    pending.retain(|run| run.finished.is_none() || !run.audit_stored);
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
        let cooldown: Option<i64> = storage.get(&format!("cooldown/{}", run.provider)).await?;
        let due = if run.finished.is_some() {
            run.next_ms
        } else {
            run.next_ms
                .max(cooldown.unwrap_or(0))
                .min(run.started_ms + MAX_RUN_MS)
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
        if run.finished.is_none() || !run.audit_stored {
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
