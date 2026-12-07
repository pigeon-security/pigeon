//! The Data export (docs/plans/data-export.md): the store copied once into a B2 bucket of its
//! own as real files, one bounded step per delivery on the backup queue. The approved export is
//! the `EXPORT` binding; a step of another generation is dropped.
//!
//! 1. **Naming** (`Step::Name`): the stored blobs in `(first_seen_ms, sha256)` order, then the
//!    received messages, each named by `pigeon_ingest::export` and recorded in
//!    `export_objects`. A dry run stops here and writes its report.
//! 2. **Copying** (`Step::Copy`): the named rows, in [`export::COPY_LANES`] lanes by `seq` that
//!    run side by side, each its own chain of pages with its cursor in D1. An object of at most 16 MiB is
//!    read from R2 (or, gone from R2, from the backup's B2 copy), checked against its SHA-256
//!    and written in one `PUT`; a larger one goes on its own deliveries (`Step::Large`), a few
//!    16 MiB parts each, its SHA-256 carried between them.
//! 3. **Indexing** (`Step::Index`): once no large copy is running, `INDEX.csv`, `INDEX.jsonl`
//!    and `SHA256SUMS`, each a multipart upload of at least 6 MiB per part.
//! 4. **Finishing** (`Step::Finish`): `README.txt` and the report in the Jobs audit.
//!
//! Names travel only in queue messages, D1 and the export bucket; the Jobs audit holds counts.

use std::collections::{BTreeMap, BTreeSet};

use pigeon_ingest::audit::FailureCategory;
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::export::{
    self, Binding, Blob, IndexCursor, IndexFile, IndexRow, Large, Mode, Named, Progress, Report,
    Sighting, Step, Tally, state,
};
use pigeon_ingest::index::Statement;
use serde_json::{Value, json};
use worker::{Env, MessageBuilder, Range, Result};

use crate::backup::{Failure, Target};
use crate::store;

fn fail(why: impl Into<String>) -> worker::Error {
    worker::Error::RustError(why.into())
}

fn now_ms() -> u64 {
    worker::js_sys::Date::now() as u64
}

/// The approved export the Worker binds, if any.
pub fn binding(env: &Env) -> Option<Binding> {
    env.var(export::BINDING)
        .ok()
        .and_then(|v| Binding::parse(&v.to_string()))
}

fn text(row: &Value, field: &str) -> String {
    match &row[field] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn opt(row: &Value, field: &str) -> Option<String> {
    row[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn int(row: &Value, field: &str) -> i64 {
    row[field].as_f64().unwrap_or(0.0) as i64
}

fn stmt(sql: impl Into<String>, params: Vec<Value>) -> Statement {
    Statement {
        sql: sql.into(),
        params,
    }
}

async fn send(env: &Env, b: &Binding, step: Step, delay: Option<u32>) -> Result<()> {
    let message = Message::Export {
        generation: env.var("BACKUP_GENERATION")?.to_string(),
        export: b.generation.clone(),
        step,
    };
    let mut builder = MessageBuilder::new(message);
    if let Some(seconds) = delay {
        builder = builder.delay_seconds(seconds);
    }
    env.queue("BACKUP_QUEUE")?.send(builder.build()).await
}

async fn progress(env: &Env, b: &Binding, phase: &str, pages: u64) -> Result<()> {
    let instance = env.var("INSTANCE")?.to_string();
    let p = Progress {
        generation: b.generation.clone(),
        phase: phase.into(),
        pages,
        updated_ms: now_ms(),
    };
    put_json(env, &export::progress_key(&instance, &b.generation), &p).await
}

async fn put_json(env: &Env, key: &str, body: &impl serde::Serialize) -> Result<()> {
    env.bucket("JOBS_AUDIT")?
        .put(
            key,
            serde_json::to_string(body).map_err(|e| fail(e.to_string()))?,
        )
        .http_metadata(worker::HttpMetadata {
            content_type: Some("application/json".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    Ok(())
}

fn b2(failure: Failure) -> worker::Error {
    fail(format!("export: {failure}"))
}

/// One export step. An error retries the delivery, which repeats the step from the same
/// message: naming skips what is named, copying what B2 already holds.
pub async fn step(env: &Env, generation: &str, step: Step, final_attempt: bool) -> Result<()> {
    let Some(b) = binding(env) else {
        return Ok(());
    };
    if b.generation != generation {
        return Ok(());
    }
    match step {
        Step::Name {
            mail,
            after_ms,
            after,
            page,
        } => name(env, &b, mail, after_ms, after, page).await,
        Step::Copy {
            after_seq,
            lane: None,
            ..
        } => fan_out(env, &b, after_seq).await,
        Step::Copy {
            after_seq,
            page,
            lane: Some(lane),
        } => copy_lane(env, &b, lane, after_seq, page, final_attempt).await,
        Step::Large(large) => copy_large(env, &b, *large, final_attempt).await,
        Step::Index {
            file,
            cursor,
            upload_id,
            etags,
            waits,
        } => index(env, &b, file, cursor, upload_id, etags, waits).await,
        Step::Finish => finish(env, &b).await,
    }
}

/// One naming page.
async fn name(
    env: &Env,
    b: &Binding,
    mail: bool,
    after_ms: i64,
    after: String,
    page: u64,
) -> Result<()> {
    if page == 0 && !mail {
        let mut first = vec![stmt(export::FILL_PARENTS, vec![])];
        first.extend(export::RESET_LANES.iter().map(|sql| stmt(*sql, vec![])));
        store::batch(env, first).await?;
    }
    progress(env, b, "naming", page).await?;
    let (named, next) = if mail {
        let rows = store::rows(
            env,
            &stmt(
                export::SELECT_MAIL,
                vec![json!(after), json!(export::NAME_PAGE)],
            ),
        )
        .await?;
        let Some(last) = rows.last() else {
            return named_all(env, b).await;
        };
        let next = Step::Name {
            mail: true,
            after_ms: 0,
            after: text(last, "item_id"),
            page: page + 1,
        };
        let named = rows
            .iter()
            .map(|r| {
                export::name_mail(
                    &text(r, "sha256"),
                    int(r, "size") as u64,
                    opt(r, "date").as_deref(),
                    opt(r, "first_seen").as_deref(),
                )
            })
            .collect::<Vec<_>>();
        (named, next)
    } else {
        let rows = store::rows(
            env,
            &stmt(
                export::SELECT_BLOBS,
                vec![json!(after_ms), json!(after), json!(export::NAME_PAGE)],
            ),
        )
        .await?;
        let Some(last) = rows.last() else {
            let next = Step::Name {
                mail: true,
                after_ms: 0,
                after: String::new(),
                page: page + 1,
            };
            return send(env, b, next, None).await;
        };
        let next = Step::Name {
            mail: false,
            after_ms: int(last, "first_seen_ms"),
            after: text(last, "sha256"),
            page: page + 1,
        };
        let shas: Vec<Value> = rows.iter().map(|r| json!(text(r, "sha256"))).collect();
        let sightings = store::rows(
            env,
            &stmt(export::select_page_sightings(shas.len()), shas.clone()),
        )
        .await?;
        let parents: BTreeSet<String> =
            store::rows(env, &stmt(export::select_parents(shas.len()), shas.clone()))
                .await?
                .iter()
                .map(|r| text(r, "sha256"))
                .collect();
        let mut by_sha: BTreeMap<String, Vec<Sighting>> = BTreeMap::new();
        for s in &sightings {
            by_sha.entry(text(s, "sha256")).or_default().push(Sighting {
                id: text(s, "id"),
                sha256: text(s, "sha256"),
                key: text(s, "key"),
                member_path: opt(s, "member_path"),
                modified: opt(s, "modified"),
                decision: text(s, "decision"),
                flags: text(s, "flags"),
                seen_ms: int(s, "seen_ms"),
            });
        }
        let named = rows
            .iter()
            .map(|r| {
                let sha = text(r, "sha256");
                export::name_blob(&Blob {
                    sightings: by_sha.remove(&sha).unwrap_or_default(),
                    has_members: parents.contains(&sha),
                    size: int(r, "size") as u64,
                    mime: text(r, "mime"),
                    r2_key: text(r, "r2_key"),
                    first_seen_ms: int(r, "first_seen_ms"),
                    sha256: sha,
                })
            })
            .collect::<Vec<_>>();
        (named, next)
    };
    record_named(env, named).await?;
    send(env, b, next, None).await
}

/// Records a page's names: rows already named keep theirs; the rest are settled against the
/// stored path keys and inserted in order.
async fn record_named(env: &Env, named: Vec<Named>) -> Result<()> {
    if named.is_empty() {
        return Ok(());
    }
    let shas: Vec<Value> = named.iter().map(|n| json!(n.sha256)).collect();
    let mut done = BTreeSet::new();
    for chunk in shas.chunks(90) {
        for r in store::rows(
            env,
            &stmt(export::select_named(chunk.len()), chunk.to_vec()),
        )
        .await?
        {
            done.insert(text(&r, "sha256"));
        }
    }
    let mut seen = BTreeSet::new();
    let todo: Vec<Named> = named
        .into_iter()
        .filter(|n| !done.contains(&n.sha256) && seen.insert(n.sha256.clone()))
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    let keys: Vec<Value> = export::candidate_keys(&todo)
        .into_iter()
        .map(Value::String)
        .collect();
    let mut taken = BTreeSet::new();
    for chunk in keys.chunks(90) {
        for r in store::rows(
            env,
            &stmt(export::select_taken(chunk.len()), chunk.to_vec()),
        )
        .await?
        {
            taken.insert(text(&r, "path_key"));
        }
    }
    let paths = export::settle(&todo, &taken);
    let statements = todo
        .iter()
        .zip(paths)
        .map(|(n, (path, suffixed))| {
            stmt(
                export::INSERT_OBJECT,
                vec![
                    json!(n.sha256),
                    json!(path),
                    json!(n.key_for(&path)),
                    json!(n.folder),
                    json!(n.r2_key),
                    json!(n.size),
                    json!(n.content_type),
                    json!(n.origin.as_str()),
                    json!(n.source_id),
                    json!(i64::from(n.renamed || suffixed)),
                    json!(i64::from(n.ext_added)),
                    json!(n.modified),
                    json!(n.state()),
                ],
            )
        })
        .collect();
    store::batch(env, statements).await
}

/// Naming is done: a dry run reports; a run copies.
async fn named_all(env: &Env, b: &Binding) -> Result<()> {
    match b.mode {
        Mode::DryRun => send(env, b, Step::Finish, None).await,
        Mode::Run => {
            send(
                env,
                b,
                Step::Copy {
                    after_seq: 0,
                    page: 0,
                    lane: None,
                },
                None,
            )
            .await
        }
    }
}

async fn set_state(env: &Env, sha: &str, state: &str, reason: Option<&str>) -> Result<()> {
    store::batch(
        env,
        vec![stmt(
            export::SET_STATE,
            vec![json!(sha), json!(state), json!(reason)],
        )],
    )
    .await
}

fn reason_of(failure: &Failure) -> String {
    serde_json::to_value(failure.reason.category)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "other".into())
}

/// Reads `length` bytes of a blob from `offset`: from R2, or, R2 not holding it, from the
/// backup's B2 copy. `None` when neither holds it.
async fn read(
    env: &Env,
    backup: &mut Option<Option<Target>>,
    r2_key: &str,
    sha: &str,
    size: u64,
    offset: u64,
    length: u64,
) -> std::result::Result<Option<Vec<u8>>, Failure> {
    if let Ok(bucket) = env.bucket("DATA") {
        let mut get = bucket.get(r2_key);
        if length != size {
            get = get.range(Range::OffsetWithLength { offset, length });
        }
        if let Some(object) = get.execute().await?
            && let Some(body) = object.body()
        {
            let bytes = body.bytes().await?;
            if bytes.len() as u64 == length {
                return Ok(Some(bytes));
            }
        }
    }
    if backup.is_none() {
        *backup = Some(Target::open(env).await.ok());
    }
    let Some(Some(target)) = backup.as_ref() else {
        return Ok(None);
    };
    let key = pigeon_ingest::datastore::backup_object_key(r2_key, sha);
    target.get_range(&key, offset, length).await
}

/// The first copy step of a run (or one an earlier Worker queued): make the lanes' cursors,
/// each after `after_seq`, and queue each lane's first page. A fan-out delivered again finds
/// the cursors made and queues nothing.
async fn fan_out(env: &Env, b: &Binding, after_seq: i64) -> Result<()> {
    progress(env, b, "copying", 0).await?;
    for lane in 0..export::COPY_LANES {
        let made = store::rows(
            env,
            &stmt(export::FAN_OUT_LANE, vec![json!(lane), json!(after_seq)]),
        )
        .await?;
        if !made.is_empty() {
            let first = Step::Copy {
                after_seq,
                page: 0,
                lane: Some(lane),
            };
            send(env, b, first, None).await?;
        }
    }
    Ok(())
}

/// One page of copy lane `lane`: its rows after `after_seq`, the same rows however often the
/// message comes ([`export::lane_page`]). Its rows copied, it moves the lane's cursor and
/// queues the lane's next page, unless a copy of this message already moved it elsewhere. A
/// lane with nothing left is done; the last one done queues the index.
async fn copy_lane(
    env: &Env,
    b: &Binding,
    lane: u32,
    after_seq: i64,
    page: u64,
    final_attempt: bool,
) -> Result<()> {
    progress(
        env,
        b,
        "copying",
        page * u64::from(export::COPY_LANES) + u64::from(lane),
    )
    .await?;
    let rows = store::rows(
        env,
        &stmt(
            export::SELECT_LANE,
            vec![
                json!(after_seq),
                json!(export::COPY_PAGE),
                json!(export::COPY_LANES),
                json!(lane),
            ],
        ),
    )
    .await?;
    if rows.is_empty() {
        store::batch(
            env,
            vec![stmt(
                export::FINISH_LANE,
                vec![json!(lane), json!(after_seq)],
            )],
        )
        .await?;
        let claimed = store::rows(env, &stmt(export::CLAIM_INDEX, vec![])).await?;
        if claimed.is_empty() {
            return Ok(());
        }
        let first = Step::Index {
            file: IndexFile::Csv,
            cursor: IndexCursor::default(),
            upload_id: None,
            etags: Vec::new(),
            waits: 0,
        };
        return send(env, b, first, None).await;
    }
    let sizes: Vec<u64> = rows.iter().map(|r| int(r, "size") as u64).collect();
    let rows = &rows[..export::lane_page(&sizes)];
    let last = rows.last().map_or(after_seq, |r| int(r, "seq"));
    // On its last delivery a page that still cannot reach B2 leaves its rows uncopied (shown
    // `named` in the report, tried again by a new round) rather than stall the lane.
    if let Err(err) = copy_rows(env, b, rows).await {
        if !final_attempt {
            return Err(err);
        }
        worker::console_log!("a Data export copy page gave up: {err}");
    }
    let moved = store::rows(
        env,
        &stmt(
            export::ADVANCE_LANE,
            vec![json!(lane), json!(after_seq), json!(last)],
        ),
    )
    .await?;
    if moved.is_empty() {
        return Ok(());
    }
    let next = Step::Copy {
        after_seq: last,
        page: page + 1,
        lane: Some(lane),
    };
    send(env, b, next, None).await
}

/// Copy the rows still to copy: a small object here, verified; a large one queued as its own
/// step. B2 being unavailable fails the delivery, to be tried again; anything else marks the
/// row and goes on.
async fn copy_rows(env: &Env, b: &Binding, rows: &[Value]) -> Result<()> {
    if !rows.iter().any(|r| export::copy_wanted(&text(r, "state"))) {
        return Ok(());
    }
    let target = Target::verified_export(env).await.map_err(b2)?;
    let mut backup = None;
    for row in rows {
        if !export::copy_wanted(&text(row, "state")) {
            continue;
        }
        let sha = text(row, "sha256");
        let path = text(row, "path");
        let size = int(row, "size") as u64;
        let r2_key = text(row, "r2_key");
        let content_type = text(row, "content_type");
        let modified = opt(row, "modified");
        if size > export::SINGLE_MAX {
            if size.div_ceil(export::PART_BYTES) > export::MAX_PARTS {
                set_state(env, &sha, state::FAILED, Some("unsupported")).await?;
                continue;
            }
            let large = Large {
                sha256: sha.clone(),
                path,
                r2_key,
                size,
                content_type,
                modified,
                from_backup: false,
                upload_id: None,
                etags: Vec::new(),
                digest: Default::default(),
            };
            send(env, b, Step::Large(Box::new(large)), None).await?;
            set_state(env, &sha, state::QUEUED, None).await?;
            continue;
        }
        match target.exists(&path, &sha, size).await {
            Ok(true) => {
                set_state(env, &sha, state::COPIED, None).await?;
                continue;
            }
            Ok(false) => {}
            Err(f) if f.reason.category == FailureCategory::B2Unavailable => return Err(b2(f)),
            Err(f) => {
                set_state(env, &sha, state::FAILED, Some(&reason_of(&f))).await?;
                continue;
            }
        }
        let bytes = match read(env, &mut backup, &r2_key, &sha, size, 0, size).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                set_state(env, &sha, state::MISSING, None).await?;
                continue;
            }
            Err(f) => return Err(b2(f)),
        };
        if pigeon_ingest::datastore::sha256_hex(&bytes) != sha {
            set_state(env, &sha, state::FAILED, Some("checksum_mismatch")).await?;
            continue;
        }
        let headers = export::object_headers(&content_type, &path, &sha, modified.as_deref());
        let written = match target.put_with(&path, &headers, &bytes).await {
            Ok(()) => target.exists(&path, &sha, size).await,
            Err(f) => Err(f),
        };
        match written {
            Ok(true) => set_state(env, &sha, state::COPIED, None).await?,
            Ok(false) => set_state(env, &sha, state::FAILED, Some("b2_refused")).await?,
            Err(f) if f.reason.category == FailureCategory::B2Unavailable => return Err(b2(f)),
            Err(f) => set_state(env, &sha, state::FAILED, Some(&reason_of(&f))).await?,
        }
    }
    Ok(())
}

/// A few parts of one large object's copy.
async fn copy_large(env: &Env, b: &Binding, mut large: Large, final_attempt: bool) -> Result<()> {
    match copy_large_parts(env, &mut large).await {
        Ok(None) => set_state(env, &large.sha256, state::COPIED, None).await,
        Ok(Some(missing)) if missing => set_state(env, &large.sha256, state::MISSING, None).await,
        Ok(Some(_)) => send(env, b, Step::Large(Box::new(large)), None).await,
        Err(f) if f.reason.category == FailureCategory::B2Unavailable && !final_attempt => {
            Err(b2(f))
        }
        Err(f) => {
            if let (Some(id), Ok(target)) = (&large.upload_id, Target::open_export(env).await) {
                let _ = target.abort_multipart(&large.path, id).await;
            }
            set_state(env, &large.sha256, state::FAILED, Some(&reason_of(&f))).await
        }
    }
}

/// `Ok(None)`: copied and verified. `Ok(Some(true))`: neither R2 nor the backup holds it.
/// `Ok(Some(false))`: parts remain, `large` advanced.
async fn copy_large_parts(
    env: &Env,
    large: &mut Large,
) -> std::result::Result<Option<bool>, Failure> {
    let target = Target::verified_export(env).await?;
    let mut backup = None;
    if large.upload_id.is_none() {
        if target
            .exists(&large.path, &large.sha256, large.size)
            .await?
        {
            return Ok(None);
        }
        let headers = export::object_headers(
            &large.content_type,
            &large.path,
            &large.sha256,
            large.modified.as_deref(),
        );
        large.upload_id = Some(target.begin_with(&large.path, &headers).await?);
    }
    let id = large.upload_id.clone().unwrap_or_default();
    for _ in 0..export::PARTS_PER_DELIVERY {
        let Some((offset, length)) = large.next_range() else {
            break;
        };
        let Some(bytes) = read(
            env,
            &mut backup,
            &large.r2_key,
            &large.sha256,
            large.size,
            offset,
            length,
        )
        .await?
        else {
            let _ = target.abort_multipart(&large.path, &id).await;
            return Ok(Some(true));
        };
        let last = offset + length == large.size;
        if last {
            let got = large.digest.clone().finish(&bytes);
            if got.as_deref() != Some(large.sha256.as_str()) {
                return Err(crate::backup::fail(
                    FailureCategory::ChecksumMismatch,
                    "the blob does not hash to its SHA-256",
                ));
            }
        } else if large.digest.update(&bytes).is_none() {
            return Err(crate::backup::fail(
                FailureCategory::Internal,
                "a part did not end on a hash block",
            ));
        }
        let number = large.etags.len() + 1;
        let etag = target.put_part(&large.path, &id, number, &bytes).await?;
        large.etags.push(etag);
    }
    if large.next_range().is_some() {
        return Ok(Some(false));
    }
    target
        .complete_multipart(&large.path, &id, &large.etags)
        .await?;
    if !target
        .exists(&large.path, &large.sha256, large.size)
        .await?
    {
        return Err(crate::backup::fail(
            FailureCategory::B2Refused,
            "B2 did not confirm the exported object",
        ));
    }
    Ok(None)
}

/// The index lines of the next rows of `file` after `cursor`, and the cursor after them.
async fn index_rows(
    env: &Env,
    file: IndexFile,
    cursor: &IndexCursor,
) -> Result<(String, IndexCursor)> {
    let mut out = String::new();
    let mut next = cursor.clone();
    let line = |row: &IndexRow| match file {
        IndexFile::Csv => row.csv(),
        _ => row.json(),
    };
    match file {
        IndexFile::Sums => {
            let rows = store::rows(
                env,
                &stmt(
                    export::SELECT_SUMS,
                    vec![json!(cursor.after_seq), json!(export::INDEX_ROWS)],
                ),
            )
            .await?;
            for r in &rows {
                out.push_str(&export::sums_line(&text(r, "sha256"), &text(r, "path")));
            }
            match rows.last() {
                Some(last) => next.after_seq = int(last, "seq"),
                None => next.done = true,
            }
        }
        _ if !cursor.mail => {
            let rows = store::rows(
                env,
                &stmt(
                    export::select_sightings(),
                    vec![json!(cursor.after), json!(export::INDEX_ROWS)],
                ),
            )
            .await?;
            for r in &rows {
                let state = IndexRow::shown_state(
                    &text(r, "decision"),
                    opt(r, "state").as_deref(),
                    opt(r, "origin").as_deref(),
                );
                out.push_str(&line(&IndexRow {
                    backup_path: if state == "unpacked" {
                        String::new()
                    } else {
                        text(r, "path")
                    },
                    sha256: text(r, "sha256"),
                    size: int(r, "size") as u64,
                    content_type: text(r, "content_type"),
                    account: text(r, "account"),
                    bucket: text(r, "bucket"),
                    original_path: text(r, "key"),
                    member_path: text(r, "member_path"),
                    modified: text(r, "modified"),
                    primary: opt(r, "source_id").is_some_and(|id| id == text(r, "id")),
                    state,
                }));
            }
            match rows.last() {
                Some(last) => next.after = text(last, "id"),
                None => {
                    next.mail = true;
                    next.after = String::new();
                }
            }
        }
        _ => {
            let rows = store::rows(
                env,
                &stmt(
                    export::SELECT_MAIL_ROWS,
                    vec![json!(cursor.after), json!(export::INDEX_ROWS)],
                ),
            )
            .await?;
            for r in &rows {
                out.push_str(&line(&IndexRow {
                    backup_path: text(r, "path"),
                    sha256: text(r, "sha256"),
                    size: int(r, "size") as u64,
                    content_type: "message/rfc822".into(),
                    account: "mail".into(),
                    bucket: String::new(),
                    original_path: opt(r, "message_id").unwrap_or_else(|| text(r, "item_id")),
                    member_path: String::new(),
                    modified: text(r, "date"),
                    primary: true,
                    state: IndexRow::shown_state("upload", opt(r, "state").as_deref(), None),
                }));
            }
            match rows.last() {
                Some(last) => next.after = text(last, "item_id"),
                None => next.done = true,
            }
        }
    }
    Ok((out, next))
}

/// One part of an index file.
#[allow(clippy::too_many_arguments)]
async fn index(
    env: &Env,
    b: &Binding,
    file: IndexFile,
    cursor: IndexCursor,
    upload_id: Option<String>,
    mut etags: Vec<String>,
    waits: u32,
) -> Result<()> {
    if file == IndexFile::Csv && upload_id.is_none() {
        let queued = store::rows(env, &stmt(export::COUNT_QUEUED, vec![])).await?;
        if queued.first().is_some_and(|r| int(r, "n") > 0) {
            if waits < export::WAIT_MAX {
                let again = Step::Index {
                    file,
                    cursor,
                    upload_id,
                    etags,
                    waits: waits + 1,
                };
                return send(env, b, again, Some(export::WAIT_SECONDS)).await;
            }
            store::batch(env, vec![stmt(export::LOSE_QUEUED, vec![])]).await?;
        }
    }
    progress(env, b, "indexing", u64::from(waits)).await?;
    let target = Target::verified_export(env).await.map_err(b2)?;
    let headers = vec![
        ("content-type".to_string(), file.content_type().to_string()),
        ("x-amz-acl".to_string(), "private".to_string()),
        (
            "x-amz-server-side-encryption".to_string(),
            "AES256".to_string(),
        ),
    ];
    let mut body = String::new();
    if file == IndexFile::Csv && upload_id.is_none() {
        body.push_str(export::CSV_HEADER);
    }
    let mut cursor = cursor;
    while body.len() < export::INDEX_PART_MIN && !cursor.done {
        let (lines, next) = index_rows(env, file, &cursor).await?;
        body.push_str(&lines);
        cursor = next;
    }
    if cursor.done && upload_id.is_none() {
        // The whole file fits one part: one `PUT`.
        target
            .put_with(file.path(), &headers, body.as_bytes())
            .await
            .map_err(b2)?;
    } else {
        let id = match upload_id {
            Some(id) => id,
            None => target.begin_with(file.path(), &headers).await.map_err(b2)?,
        };
        if !body.is_empty() || etags.is_empty() {
            let etag = target
                .put_part(file.path(), &id, etags.len() + 1, body.as_bytes())
                .await
                .map_err(b2)?;
            etags.push(etag);
        }
        if !cursor.done {
            let next = Step::Index {
                file,
                cursor,
                upload_id: Some(id),
                etags,
                waits,
            };
            return send(env, b, next, None).await;
        }
        target
            .complete_multipart(file.path(), &id, &etags)
            .await
            .map_err(b2)?;
    }
    let next = match file.next() {
        Some(file) => Step::Index {
            file,
            cursor: IndexCursor::default(),
            upload_id: None,
            etags: Vec::new(),
            waits,
        },
        None => Step::Finish,
    };
    send(env, b, next, None).await
}

async fn tallies(env: &Env, sql: &str) -> Result<BTreeMap<String, Tally>> {
    Ok(store::rows(env, &stmt(sql, vec![]))
        .await?
        .iter()
        .map(|r| {
            (
                text(r, "k"),
                Tally {
                    objects: int(r, "n") as u64,
                    bytes: int(r, "b") as u64,
                },
            )
        })
        .collect())
}

/// The README (a run) and the report.
async fn finish(env: &Env, b: &Binding) -> Result<()> {
    let instance = env.var("INSTANCE")?.to_string();
    let by_origin = tallies(env, export::REPORT_BY_ORIGIN).await?;
    let by_state = tallies(env, export::REPORT_BY_STATE).await?;
    let folders = tallies(env, export::REPORT_FOLDERS).await?;
    let flags = store::rows(env, &stmt(export::REPORT_FLAGS, vec![])).await?;
    let reasons = store::rows(env, &stmt(export::REPORT_REASONS, vec![])).await?;
    let rows = store::rows(env, &stmt(export::count_index_rows(), vec![])).await?;
    let index_rows = rows.first().map_or(0, |r| int(r, "n") as u64);
    let objects = by_origin
        .iter()
        .filter(|(k, _)| k.as_str() != "unpacked")
        .fold(Tally::default(), |t, (_, v)| Tally {
            objects: t.objects + v.objects,
            bytes: t.bytes + v.bytes,
        });
    let mut folder_list: Vec<export::FolderCount> = folders
        .into_iter()
        .map(|(folder, t)| export::FolderCount {
            folder,
            objects: t.objects,
            bytes: t.bytes,
        })
        .collect();
    folder_list.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.folder.cmp(&b.folder)));
    let folder_count = folder_list.len() as u64;
    folder_list.truncate(60);
    if b.mode == Mode::Run {
        let target = Target::verified_export(env).await.map_err(b2)?;
        let readme = export::readme(objects.objects, index_rows);
        let headers = vec![
            (
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            ),
            ("x-amz-acl".to_string(), "private".to_string()),
            (
                "x-amz-server-side-encryption".to_string(),
                "AES256".to_string(),
            ),
        ];
        target
            .put_with("README.txt", &headers, readme.as_bytes())
            .await
            .map_err(b2)?;
    }
    let flags = flags.first().cloned().unwrap_or(Value::Null);
    let report = Report {
        schema_version: 1,
        instance: instance.clone(),
        generation: b.generation.clone(),
        mode: b.mode.as_str().into(),
        finished_ms: now_ms(),
        objects,
        by_origin,
        by_state,
        folders: folder_list,
        folder_count,
        renamed: int(&flags, "renamed") as u64,
        ext_added: int(&flags, "ext_added") as u64,
        index_rows,
        failed_by_reason: reasons
            .iter()
            .map(|r| (text(r, "k"), int(r, "n") as u64))
            .collect(),
        index_written: b.mode == Mode::Run,
        stopped: None,
    };
    put_json(env, &export::report_key(&instance, &b.generation), &report).await?;
    progress(env, b, "finished", 0).await
}
