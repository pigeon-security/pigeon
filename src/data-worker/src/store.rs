//! The lite data store's runtime (docs/plans/email.md): the email handler's bindings over R2
//! and D1, the signed read ops at `/data/call`, and the B2 backup consumer (ingest.md
//! decision 10). The decisions are in [`crate::mail`] and `pigeon_ingest::datastore`; this file
//! only moves bytes and rows.

use futures_util::StreamExt;
use pigeon_ingest::datastore::{self, CallRequest, DataCall, EmailConfig};
use pigeon_ingest::datastore_stats::{self, PageStats};
use pigeon_ingest::index::Statement;
use pigeon_ingest::managed_destination::blake3_hex;
use serde_json::{Value, json};
use std::collections::HashMap;
use worker::js_sys::Reflect;
use worker::wasm_bindgen::{JsCast, JsValue};
use worker::wasm_bindgen_futures::JsFuture;
use worker::{
    D1Database, D1PreparedStatement, Env, ForwardableEmailMessage, Headers, Response, Result,
    console_log,
};

use crate::mail::{self, Bindings, Published, Verdict};

/// The data bucket, `{store}`: `{instance}-data` unless the record names its own store.
const DATA: &str = "DATA";
/// The data D1 database, `{store}`, named as the bucket.
const DB: &str = "DB";
const CATALOG: &str = "CATALOG";

fn fail(reason: impl Into<String>) -> worker::Error {
    worker::Error::RustError(reason.into())
}

/// Now, RFC 3339 UTC.
pub fn now_rfc3339() -> String {
    String::from(worker::js_sys::Date::new_0().to_iso_string())
}

/// A JSON parameter as a D1 value.
pub fn js(v: &Value) -> JsValue {
    match v {
        Value::Null => JsValue::NULL,
        Value::Bool(b) => JsValue::from_bool(*b),
        Value::Number(n) => JsValue::from_f64(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => JsValue::from_str(s),
        other => JsValue::from_str(&other.to_string()),
    }
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

/// Runs `statements` as one D1 batch.
pub(crate) async fn batch(env: &Env, statements: Vec<Statement>) -> Result<()> {
    batch_in(env.d1(DB)?, statements).await
}

pub(crate) fn catalog_db(env: &Env) -> Result<D1Database> {
    // Existing single-database deployments can keep reading their old projections.
    match catalog_binding(env)? {
        Some(db) => Ok(db),
        None => env.d1(DB),
    }
}

fn catalog_binding(env: &Env) -> Result<Option<D1Database>> {
    if Reflect::get(env, &JsValue::from_str(CATALOG))?.is_undefined() {
        return Ok(None);
    }
    env.d1(CATALOG).map(Some)
}

pub(crate) fn has_catalog(env: &Env) -> bool {
    env.d1(CATALOG).is_ok()
}

pub(crate) async fn catalog_batch(env: &Env, statements: Vec<Statement>) -> Result<()> {
    batch_in(catalog_db(env)?, statements).await
}

async fn batch_in(db: D1Database, statements: Vec<Statement>) -> Result<()> {
    let mut prepared: Vec<D1PreparedStatement> = Vec::new();
    for s in statements {
        let params: Vec<JsValue> = s.params.iter().map(js).collect();
        prepared.push(db.prepare(&s.sql).bind(&params)?);
    }
    for result in db.batch(prepared).await? {
        if let Some(e) = result.error() {
            return Err(fail(format!("D1: {e}")));
        }
    }
    Ok(())
}

/// The rows of one query.
pub(crate) async fn rows(env: &Env, s: &Statement) -> Result<Vec<Value>> {
    rows_in(&env.d1(DB)?, s).await
}

pub(crate) async fn catalog_rows(env: &Env, s: &Statement) -> Result<Vec<Value>> {
    rows_in(&catalog_db(env)?, s).await
}

async fn rows_in(db: &D1Database, s: &Statement) -> Result<Vec<Value>> {
    let params: Vec<JsValue> = s.params.iter().map(js).collect();
    let result = db.prepare(&s.sql).bind(&params)?.all().await?;
    if let Some(error) = result.error() {
        return Err(fail(format!("D1: {error}")));
    }
    result.results::<Value>()
}

/// A raw D1 result's metadata as [`datastore::D1Meta`], whose counts are `u64`.
fn meta_of(result: &worker::worker_sys::types::D1Result) -> Result<datastore::D1Meta> {
    if let Some(error) = result.error()? {
        return Err(fail(format!("D1: {error}")));
    }
    let meta = result.meta()?;
    worker::serde_wasm_bindgen::from_value(meta.into())
        .map_err(|error| fail(format!("D1 result metadata: {error}")))
}

/// Run one statement and answer its metadata. Use this, never `worker::D1Result::meta()`: the
/// Workers SDK reads D1's metadata into `usize`, which only holds 4 GiB in WASM, and D1 reports
/// the database's size (`size_after`) on every statement, so past 4 GiB that call fails on any
/// statement, whatever field it was for.
pub(crate) async fn run_meta(
    db: &D1Database,
    sql: &str,
    params: &[JsValue],
) -> Result<datastore::D1Meta> {
    use worker::worker_sys::types::{D1Database as RawDatabase, D1Result as RawResult};
    let db: &RawDatabase = db.as_ref().unchecked_ref();
    let params: worker::js_sys::Array = params.iter().collect();
    let result: RawResult = JsFuture::from(db.prepare(sql)?.bind(params)?.run()?)
        .await?
        .unchecked_into();
    meta_of(&result)
}

/// Rows changed by one statement, from [`run_meta`].
pub(crate) async fn run_changes(db: &D1Database, sql: &str, params: &[JsValue]) -> Result<u64> {
    Ok(run_meta(db, sql, params).await?.changes.unwrap_or(0))
}

async fn database_size(db: &D1Database) -> Result<u64> {
    // The Workers SDK uses usize for D1 metadata, which only holds 4 GiB in WASM.
    // Read Cloudflare's result metadata directly so a 10 GB file can be represented.
    use worker::worker_sys::types::{D1Database as RawDatabase, D1Result as RawResult};
    let db: &RawDatabase = db.as_ref().unchecked_ref();
    let result: RawResult = JsFuture::from(db.prepare("SELECT 1")?.all()?)
        .await?
        .unchecked_into();
    meta_of(&result)?
        .size_after
        .ok_or_else(|| fail("D1 did not return its database size"))
}

/// The three page probes and D1's allocated size from the same read batch. Any
/// unsupported or inconsistent result leaves the occupied size unknown.
async fn database_pages(db: &D1Database) -> Option<(u64, PageStats)> {
    use worker::js_sys::Array;
    use worker::worker_sys::types::{D1Database as RawDatabase, D1Result as RawResult};

    let db: &RawDatabase = db.as_ref().unchecked_ref();
    let statements = Array::new();
    for sql in datastore_stats::PAGE_PRAGMAS {
        statements.push(&db.prepare(sql).ok()?.into());
    }
    let results = JsFuture::from(db.batch(statements).ok()?)
        .await
        .ok()?
        .dyn_into::<Array>()
        .ok()?;
    if results.length() != 3 {
        return None;
    }
    let count = |index: u32, field: &str| {
        let result: RawResult = results.get(index).unchecked_into();
        let allocated = meta_of(&result).ok()?.size_after?;
        let rows = result.results().ok()??;
        let row: Value = worker::serde_wasm_bindgen::from_value(rows.get(0)).ok()?;
        Some((allocated, row[field].as_u64()?))
    };
    let (allocated, page_count) = count(0, datastore_stats::PAGE_FIELDS[0])?;
    let (size_allocated, page_size) = count(1, datastore_stats::PAGE_FIELDS[1])?;
    let (free_allocated, freelist_count) = count(2, datastore_stats::PAGE_FIELDS[2])?;
    if allocated != size_allocated || allocated != free_allocated {
        return None;
    }
    let pages = PageStats::validated(allocated, page_count, page_size, freelist_count)?;
    Some((allocated, pages))
}

async fn binding_size(db: &D1Database) -> Value {
    if let Some((bytes, pages)) = database_pages(db).await {
        let mut answer = json!(pages);
        answer["bytes"] = json!(bytes);
        return answer;
    }
    match database_size(db).await {
        Ok(bytes) => json!({"bytes":bytes}),
        Err(error) => json!({"error":error.to_string()}),
    }
}

pub(crate) async fn database_sizes(env: &Env) -> Value {
    let main = match env.d1(DB) {
        Ok(db) => binding_size(&db).await,
        Err(error) => json!({"error":error.to_string()}),
    };
    let catalog = match catalog_binding(env) {
        Ok(None) => Value::Null,
        Ok(Some(db)) => binding_size(&db).await,
        Err(error) => json!({"error":error.to_string()}),
    };
    json!({"main":main,"catalog":catalog,"watermark_bytes":datastore::DATABASE_WATERMARK_BYTES})
}

async fn database_tables(
    db: &D1Database,
    allocated: Option<u64>,
    selected: Option<&str>,
) -> Result<Vec<Value>> {
    let present = rows_in(db, &datastore_stats::present_tables_query()).await?;
    let physical =
        if allocated.is_some_and(|bytes| bytes <= datastore_stats::DBSTAT_MAX_ALLOCATED_BYTES) {
            rows_in(db, &datastore_stats::dbstat_query())
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    let mut stats = Vec::new();
    for table in datastore_stats::table_names().filter(|table| {
        selected.is_none_or(|selected| *table == selected)
            && present
                .iter()
                .any(|row| row["name"].as_str() == Some(table))
    }) {
        let columns = match datastore_stats::columns_query(table) {
            Some(query) => rows_in(db, &query).await.unwrap_or_default(),
            None => Vec::new(),
        };
        let columns: Vec<&str> = columns
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        let exact =
            match selected.and_then(|_| datastore_stats::sample_query(table, &columns, true)) {
                Some(query) => rows_in(db, &query).await.unwrap_or_default(),
                None => Vec::new(),
            };
        let bounded = if exact.is_empty() {
            match datastore_stats::sample_query(table, &columns, false) {
                Some(query) => rows_in(db, &query).await.unwrap_or_default(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let physical = physical
            .iter()
            .find(|row| row["table_name"].as_str() == Some(table));
        let mut summary = datastore_stats::table_stats(
            table,
            exact.first().or_else(|| bounded.first()),
            physical,
            !exact.is_empty(),
        );
        if selected.is_some() && summary["row_count_exact"].as_bool() != Some(true) {
            summary["exact_count_unavailable"] = json!(true);
        }
        stats.push(summary);
    }
    Ok(stats)
}

/// Do not send provider errors or values from rows back to the caller.
async fn binding_stats(db: &D1Database, selected: Option<&str>) -> Value {
    let sizes = binding_size(db).await;
    let allocated = sizes["bytes"].as_u64();
    let mut answer = if let Some(bytes) = allocated {
        let mut answer = sizes;
        answer["allocated_bytes"] = json!(bytes);
        answer["watermark_basis"] = json!(if answer["used_bytes"].is_u64() {
            "used"
        } else {
            "allocated"
        });
        answer
    } else {
        json!({"allocated_bytes":null,"size_error":"D1 size unavailable"})
    };
    answer["tables"] = match database_tables(db, allocated, selected).await {
        Ok(tables) => json!(tables),
        Err(_) => {
            answer["tables_error"] = json!("D1 table inventory unavailable");
            Value::Null
        }
    };
    answer
}

async fn database_stats(env: &Env, selected: Option<&str>) -> Value {
    let unavailable = || json!({"error":"D1 binding unavailable"});
    let main = match env.d1(DB) {
        Ok(db) => binding_stats(&db, selected).await,
        Err(_) => unavailable(),
    };
    let catalog = match catalog_binding(env) {
        Ok(None) => Value::Null,
        Ok(Some(db)) => binding_stats(&db, selected).await,
        Err(_) => unavailable(),
    };
    json!({"main":main,"catalog":catalog,"watermark_bytes":datastore::DATABASE_WATERMARK_BYTES})
}

/// Size at the start of a bounded write. Leave the replay checkpoint untouched when paused.
pub(crate) async fn catalog_capacity_issue(env: &Env) -> Result<Option<String>> {
    capacity_issue(&catalog_db(env)?, "Catalog").await
}

pub(crate) async fn mail_capacity_issue(env: &Env) -> Result<Option<String>> {
    capacity_issue(&env.d1(DB)?, "Mail").await
}

async fn capacity_issue(db: &D1Database, label: &str) -> Result<Option<String>> {
    let watermark = datastore::DATABASE_WATERMARK_BYTES;
    let allocated = database_size(db).await?;
    if allocated < watermark {
        return Ok(None);
    }
    let page_stats = database_pages(db).await;
    let (bytes, basis) = match page_stats {
        Some((_, pages)) => (pages.used_bytes, "used"),
        None => (allocated, "allocated"),
    };
    Ok((bytes >= watermark).then(|| {
        format!("{label} writes paused: D1 has {bytes} {basis} bytes, at or above the {watermark}-byte watermark.")
    }))
}

/// The handler's bindings in the Workers runtime.
pub struct Runtime<'a> {
    env: &'a Env,
    dry_run: bool,
}

impl<'a> Runtime<'a> {
    pub fn new(env: &'a Env) -> Self {
        Self {
            env,
            dry_run: false,
        }
    }

    pub fn dry_run(env: &'a Env) -> Self {
        Self { env, dry_run: true }
    }
}

impl Bindings for Runtime<'_> {
    async fn publish(
        &self,
        key: &str,
        bytes: &[u8],
        sha256: &str,
    ) -> std::result::Result<Published, String> {
        publish(self.env, key, bytes, sha256, self.dry_run)
            .await
            .map_err(|_| "R2 could not confirm the blob".into())
    }

    async fn run(&self, statements: Vec<Statement>) -> std::result::Result<(), String> {
        if self.dry_run {
            return Ok(());
        }
        batch(self.env, statements)
            .await
            .map_err(|_| "D1 batch failed".into())
    }

    async fn config(&self) -> std::result::Result<Option<EmailConfig>, String> {
        let found = rows(self.env, &datastore::config_query())
            .await
            .map_err(|_| "D1 read failed".to_string())?;
        let Some(row) = found.first() else {
            return Ok(None);
        };
        let text = row["value"].as_str().unwrap_or_default();
        serde_json::from_str(text)
            .map(Some)
            .map_err(|_| "the configuration is not readable".into())
    }
}

pub(crate) async fn publish(
    env: &Env,
    key: &str,
    bytes: &[u8],
    sha256: &str,
    dry_run: bool,
) -> Result<Published> {
    use crate::managed_dest::{create_only, head_of};

    let bucket = env.bucket(DATA)?;
    let size = bytes.len() as u64;
    let blake3 = blake3_hex(bytes);
    let held = match bucket.head(key).await? {
        Some(object) => object,
        None if dry_run => return Ok(Published::WouldCreate),
        None => {
            let metadata = HashMap::from([
                ("sha256".into(), sha256.to_owned()),
                ("blake3".into(), blake3.clone()),
                ("size".into(), size.to_string()),
            ]);
            let written = bucket
                .put(key, bytes.to_vec())
                .sha256(unhex(sha256))
                .custom_metadata(metadata)
                .only_if(create_only())
                .execute()
                .await?;
            if written.is_some() {
                return Ok(Published::Created);
            }
            bucket
                .head(key)
                .await?
                .ok_or_else(|| fail("a conditional write lost its object"))?
        }
    };
    let head = head_of(&held)?;
    if head.matches_bytes(size, sha256, Some(&blake3)) {
        return Ok(Published::Present);
    }
    if head.sha256.is_none() && head.size == size {
        // Objects from older clients may have no attestation. Verify their bytes without
        // rewriting the existing key or allocating a second complete message in memory.
        let object = bucket
            .get(key)
            .only_if(worker::Conditional {
                etag_matches: Some(held.etag()),
                ..Default::default()
            })
            .execute()
            .await?;
        if let Some(body) = object.as_ref().and_then(worker::Object::body) {
            let mut stream = body.stream()?;
            let mut hash = mail::Hasher::default();
            while let Some(part) = stream.next().await {
                hash.update(&part?);
                if hash.size() > size {
                    return Err(fail("existing payload identity differs"));
                }
            }
            let actual = hash.finish();
            if actual.size == size && actual.sha256 == sha256 {
                return Ok(Published::Present);
            }
        }
    }
    Err(fail("existing payload identity differs"))
}

/// Email Routing's handler: stream and hash the bytes, store them once with their rows, then
/// forward when the configuration says so. Logs only the id, size, mailbox and outcome.
pub async fn email(message: ForwardableEmailMessage, env: &Env) -> Result<()> {
    let received_at = now_rfc3339();
    let envelope_from = message.from();
    let envelope_to = message.to();
    let loop_marks: Vec<String> = message
        .headers()
        .get(datastore::LOOP_HEADER)
        .ok()
        .flatten()
        .into_iter()
        .collect();
    let mut hasher = mail::Hasher::default();
    let mut raw = Vec::new();
    let mut stream = message.raw_byte_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        if hasher.size() > datastore::ROUTING_MAX_MESSAGE {
            message.set_reject(mail::TOO_LARGE);
            console_log!("{}", mail::log_line("-", hasher.size(), "-", "rejected"));
            return Ok(());
        }
        raw.extend_from_slice(&chunk);
    }
    let content = hasher.finish();
    let runtime = Runtime::new(env);
    let incoming = mail::Incoming {
        envelope_from: &envelope_from,
        envelope_to: &envelope_to,
        raw: &raw,
        content: content.clone(),
        loop_marks,
        received_at: received_at.clone(),
    };
    match mail::receive(&runtime, &incoming).await {
        Verdict::Reject(reason) => {
            message.set_reject(&reason);
            console_log!(
                "{}",
                mail::log_line(&content.sha256, content.size, "-", "rejected")
            );
        }
        Verdict::Stored(s) => {
            let (outcome, error) = if s.looped {
                ("loop", None)
            } else if let Some(to) = &s.forward {
                let headers = Headers::new();
                headers.set(datastore::LOOP_HEADER, &s.instance)?;
                match message.forward_with_headers(to, &headers.0).await {
                    Ok(_) => ("forwarded", None),
                    // Cloudflare's reason, never the destination or the content.
                    Err(e) => (
                        "forward_failed",
                        Some(mail::forward_error(&String::from(e.message()), to)),
                    ),
                }
            } else {
                ("stored", None)
            };
            let row = mail::delivery_row(&s, &envelope_to, &received_at, outcome, error.as_deref());
            if runtime.run(vec![row]).await.is_err() {
                console_log!("email {} delivery not recorded", s.item_id);
            }
            console_log!(
                "{}",
                mail::log_line(&s.item_id, s.size, &s.mailbox, outcome)
            );
        }
    }
    Ok(())
}

/// Reads object `key` as text, at most `max` bytes; `None` when it is absent or larger.
async fn small_text(env: &Env, key: &str, max: u64) -> Result<Option<String>> {
    let bucket = env.bucket(DATA)?;
    let Some(object) = bucket.get(key).execute().await? else {
        return Ok(None);
    };
    if object.size() > max {
        return Ok(None);
    }
    let Some(body) = object.body() else {
        return Ok(None);
    };
    Ok(String::from_utf8(body.bytes().await?).ok())
}

/// Answers one checked read op.
pub async fn answer(env: &Env, call: &DataCall) -> Result<Value> {
    match call {
        DataCall::DatabaseSizes => Ok(database_sizes(env).await),
        DataCall::DatabaseStats { table } => Ok(database_stats(env, table.as_deref()).await),
        DataCall::Status => {
            let q = datastore::status_queries();
            let counts = rows(env, &q[0]).await?;
            let deliveries = rows(env, &q[1]).await?;
            let config = Runtime::new(env).config().await.ok().flatten();
            Ok(json!({
                "configured": config.is_some(),
                "config_digest": config.as_ref().map(EmailConfig::digest),
                "counts": counts.first().cloned().unwrap_or(Value::Null),
                "deliveries": deliveries,
            }))
        }
        DataCall::Mailboxes => Ok(json!({
            "mailboxes": rows(env, &datastore::mailboxes_query()).await?
        })),
        DataCall::List(q) => {
            let found = rows(env, &datastore::list_query(q)).await?;
            Ok(datastore::list_answer(&found, q.limit))
        }
        DataCall::ListImported(q) => {
            let found = rows(env, &datastore::imported_list_query(q)).await?;
            Ok(datastore::list_answer(&found, q.limit))
        }
        DataCall::ListProtonExport(q) => {
            let found = rows(env, &datastore::proton_export_list_query(q)).await?;
            Ok(datastore::list_answer(&found, q.limit))
        }
        DataCall::Get { id } => {
            let qs = datastore::get_queries(id);
            let item = rows(env, &qs[0]).await?;
            let email = rows(env, &qs[1]).await?;
            let sightings = rows(env, &qs[2]).await?;
            let attachments = rows(env, &qs[3]).await?;
            let max = datastore::OBJECT_INLINE_MAX;
            let text = small_text(env, &mail::text_key(id), max).await?;
            let html = match email.first().and_then(|e| e["html_ref"].as_str()) {
                Some(sha) => small_text(env, &pigeon_ingest::blob_key(sha), max).await?,
                None => None,
            };
            Ok(
                datastore::get_answer(&item, &email, &sightings, &attachments, text, html)
                    .unwrap_or(Value::Null),
            )
        }
        DataCall::Objects {
            prefix,
            cursor,
            limit,
        } => {
            if prefix.is_empty() {
                return Ok(json!({
                    "objects": [],
                    "prefixes": datastore::READABLE_PREFIXES,
                    "next": null,
                }));
            }
            let bucket = env.bucket(DATA)?;
            let mut list = bucket
                .list()
                .prefix(prefix.clone())
                .delimiter("/")
                .limit(limit.unwrap_or(100).clamp(1, 1000));
            if let Some(c) = cursor {
                list = list.cursor(c.clone());
            }
            let page = list.execute().await?;
            let objects: Vec<Value> = page
                .objects()
                .iter()
                .map(|o| {
                    json!({
                        "key": o.key(),
                        "size": o.size(),
                        "etag": o.etag(),
                        "last_modified": String::from(
                            worker::js_sys::Date::new(&JsValue::from_f64(o.uploaded().as_millis() as f64))
                                .to_iso_string()
                        ),
                    })
                })
                .collect();
            Ok(json!({
                "objects": objects,
                "prefixes": page.delimited_prefixes(),
                "next": if page.truncated() { page.cursor() } else { None },
            }))
        }
        DataCall::Object { key } => {
            let bucket = env.bucket(DATA)?;
            let Some(head) = bucket.head(key.clone()).await? else {
                return Err(fail("no such object"));
            };
            if head.size() > datastore::OBJECT_INLINE_MAX {
                return Err(fail(format!(
                    "the object is {} bytes, over the {} byte inline limit",
                    head.size(),
                    datastore::OBJECT_INLINE_MAX
                )));
            }
            let Some(object) = bucket.get(key.clone()).execute().await? else {
                return Err(fail("no such object"));
            };
            let content_type = object.http_metadata().content_type;
            let bytes = match object.body() {
                Some(b) => b.bytes().await?,
                None => Vec::new(),
            };
            let size = bytes.len();
            let (encoding, body) = match String::from_utf8(bytes) {
                Ok(text) => ("utf-8", text),
                Err(e) => ("base64", pigeon_core::git::base64(e.as_bytes())),
            };
            Ok(json!({
                "key": key, "content_type": content_type, "size": size,
                "encoding": encoding, "body": body,
            }))
        }
    }
}

/// Serves a signed `/data/call` whose body `body` was verified: refuses another instance's
/// request with 404 and a bad op with 400, else answers it.
pub async fn call(env: &Env, body: &[u8]) -> Result<Response> {
    let Ok(request) = serde_json::from_slice::<CallRequest>(body) else {
        return Ok(Response::from_json(&json!({ "error": "not a data call" }))?.with_status(400));
    };
    let instance = env.var("INSTANCE").map(|v| v.to_string()).ok();
    if instance.as_deref() != Some(request.instance.as_str()) {
        return Response::empty().map(|r| r.with_status(404));
    }
    if let Some(why) = datastore::call_problem(&request.call) {
        return Ok(Response::from_json(&json!({ "error": why }))?.with_status(400));
    }
    match answer(env, &request.call).await {
        Ok(v) => Response::from_json(&v),
        Err(e) => Ok(Response::from_json(&json!({ "error": e.to_string() }))?.with_status(502)),
    }
}
