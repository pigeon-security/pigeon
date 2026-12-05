//! Dehydrating the store (docs/plans/data-dehydrate.md): the freeze the Worker keeps while its
//! `DEHYDRATE` binding says so, and the verify job, one bounded page per queue delivery.
//!
//! A verify page lists at most `dehydrate::PAGE` R2 objects from its cursor, finds each one's
//! SHA-256 (its key, its R2 checksum, or a bounded hash), `HEAD`s its B2 copy and classifies
//! it. It uploads its manifest part to B2 (the names stay there), writes its summary and the
//! run's progress to the Jobs audit (counts only), and queues the next page with the totals so
//! far. The last page writes the manifest's `index.json` to B2 and the report to the Jobs audit.

use std::collections::BTreeMap;

use futures_util::StreamExt;
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::datastore;
use pigeon_ingest::dehydrate::{
    self, Binding, BucketChecks, Index, ManifestLine, ManifestRef, Outcome, PageResults, PartRef,
    Progress, Report, Totals,
};
use sha2::{Digest, Sha256};
use worker::{Env, Include, Result};

use crate::backup::Target;

/// What the `DEHYDRATE` binding says: `None` when the store is neither frozen nor dehydrated.
pub fn binding(env: &Env) -> Option<Binding> {
    env.var(dehydrate::BINDING)
        .ok()
        .and_then(|v| Binding::parse(&v.to_string()))
}

fn fail(why: impl Into<String>) -> worker::Error {
    worker::Error::RustError(why.into())
}

fn now_ms() -> u64 {
    worker::js_sys::Date::now() as u64
}

/// The arguments of one verify page, as its queue message carries them.
pub struct Page {
    pub generation: String,
    pub run: String,
    pub page: u32,
    pub cursor: Option<String>,
    pub frozen_since_ms: u64,
    pub min_retention_days: u32,
    pub totals: Totals,
    pub bucket_checks: Option<BucketChecks>,
}

async fn put_json(bucket: &worker::Bucket, key: &str, body: &impl serde::Serialize) -> Result<()> {
    bucket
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

async fn get_json<T: serde::de::DeserializeOwned>(
    bucket: &worker::Bucket,
    key: &str,
) -> Result<Option<T>> {
    let Some(object) = bucket.get(key).execute().await? else {
        return Ok(None);
    };
    let Some(body) = object.body() else {
        return Ok(None);
    };
    Ok(serde_json::from_slice(&body.bytes().await?).ok())
}

/// One verify page. An error retries the delivery, which runs the page again from the same
/// message and writes the same results.
pub async fn verify(env: &Env, page: Page) -> Result<()> {
    if !dehydrate::valid_generation(&page.run) {
        return Ok(());
    }
    let instance = env.var("INSTANCE")?.to_string();
    let audit = env.bucket("JOBS_AUDIT")?;
    let progress_key = dehydrate::progress_key(&instance, &page.run);
    let progress: Option<Progress> = get_json(&audit, &progress_key).await?;
    if dehydrate::already_done(progress.as_ref(), &page.run, page.page) {
        return Ok(());
    }
    let report = |checks: BucketChecks, totals: &Totals, manifest, stopped| Report {
        schema_version: 1,
        instance: instance.clone(),
        generation: page.run.clone(),
        frozen_since_ms: page.frozen_since_ms,
        requested_ms: page.run.parse().unwrap_or_default(),
        finished_ms: now_ms(),
        min_retention_days: page.min_retention_days,
        bucket_checks: checks,
        r2_objects: totals.objects,
        bytes: totals.bytes,
        counts: totals.counts,
        newest_uploaded_ms: totals.newest_uploaded_ms,
        min_retain_until_ms: totals.min_retain_until_ms,
        manifest,
        stopped,
    };
    let report_key = dehydrate::report_key(&instance, &page.run);
    if binding(env) != Some(Binding::Frozen) {
        let checks = page.bucket_checks.clone().unwrap_or_default();
        let stopped = report(
            checks,
            &page.totals,
            None,
            Some(
                "the Data store is not frozen: freeze it (data.dehydrate) and verify again".into(),
            ),
        );
        return put_json(&audit, &report_key, &stopped).await;
    }
    let target = Target::open(env)
        .await
        .map_err(|f| fail(format!("the backup destination: {f}")))?;
    let checks = match page.bucket_checks.clone() {
        Some(checks) => checks,
        None => target
            .bucket_checks()
            .await
            .map_err(|f| fail(format!("the backup bucket's checks: {f}")))?,
    };
    if !checks.passed() {
        let why = checks.problems.join("; ");
        let stopped = report(checks, &page.totals, None, Some(why));
        return put_json(&audit, &report_key, &stopped).await;
    }

    let data = env.bucket("DATA")?;
    let mut list = data
        .list()
        .limit(dehydrate::PAGE)
        .include(vec![Include::HttpMetadata, Include::CustomMetadata]);
    if let Some(cursor) = &page.cursor {
        list = list.cursor(cursor);
    }
    let listed = list.execute().await?;
    let next = if listed.truncated() {
        Some(
            listed
                .cursor()
                .filter(|c| Some(c) != page.cursor.as_ref())
                .ok_or_else(|| fail("R2 omitted or repeated the verify continuation"))?,
        )
    } else {
        None
    };
    let now = now_ms();
    let mut results = PageResults::new(page.page);
    for object in listed.objects() {
        let key = object.key();
        let size = object.size();
        let uploaded = object.uploaded().as_millis();
        let content_type = object.http_metadata().content_type;
        let custom: BTreeMap<String, String> = object
            .custom_metadata()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let sha = match sha_of(&data, &key, size).await {
            Ok(sha) => sha,
            Err(err) => {
                worker::console_log!("a dehydrate check could not read an object: {err}");
                None
            }
        };
        let Some(sha) = sha else {
            results.add(size, uploaded, Outcome::Unreadable, None, None);
            continue;
        };
        let b2 = datastore::backup_object_key(&key, &sha);
        let (outcome, until) = match target.head(&b2).await {
            Ok(head) => (
                dehydrate::classify(
                    &key,
                    size,
                    &sha,
                    head.as_ref(),
                    now,
                    page.min_retention_days,
                ),
                head.as_ref().and_then(|h| h.locked_until_ms()),
            ),
            Err(failure) => {
                worker::console_log!("a dehydrate check could not read a B2 copy: {failure}");
                (Outcome::Unreadable, None)
            }
        };
        let line = ManifestLine::new(&key, size, &sha, content_type, custom, uploaded);
        results.add(size, uploaded, outcome, until, Some(line));
    }
    let (body, summary) = results.finish();
    let prefix = dehydrate::manifest_prefix(&page.run);
    if let (Some(body), Some(part)) = (&body, &summary.part) {
        target
            .put_manifest(
                &format!("{prefix}{}", part.name),
                body.as_bytes(),
                "application/x-ndjson",
            )
            .await
            .map_err(|f| fail(format!("a manifest part: {f}")))?;
    }
    // The summary carries its part's reference as custom metadata too, so the last page lists
    // the parts in one bounded pass.
    let mut meta = std::collections::HashMap::new();
    if let Some(part) = &summary.part {
        meta.insert("part".to_string(), part.name.clone());
        meta.insert("sha256".to_string(), part.sha256.clone());
        meta.insert("lines".to_string(), part.lines.to_string());
    }
    audit
        .put(
            dehydrate::page_key(&instance, &page.run, page.page),
            serde_json::to_string(&summary).map_err(|e| fail(e.to_string()))?,
        )
        .custom_metadata(meta)
        .execute()
        .await?;
    let totals = page.totals.with(&summary);
    let done = Progress {
        schema_version: 1,
        generation: page.run.clone(),
        pages_done: page.page + 1,
        totals: totals.clone(),
        bucket_checks: checks.clone(),
        updated_ms: now,
    };
    match next {
        Some(_) if page.page + 1 >= dehydrate::MAX_PAGES => {
            let stopped = report(
                checks,
                &totals,
                None,
                Some("the store holds more objects than one verify run checks".into()),
            );
            put_json(&audit, &report_key, &stopped).await?;
        }
        Some(cursor) => {
            let message = Message::Verify {
                generation: page.generation.clone(),
                run: page.run.clone(),
                page: page.page + 1,
                cursor: Some(cursor),
                frozen_since_ms: page.frozen_since_ms,
                min_retention_days: page.min_retention_days,
                totals: totals.clone(),
                bucket_checks: Some(checks.clone()),
            };
            env.queue("BACKUP_QUEUE")?.send(message).await?;
        }
        None => {
            let parts = parts(&audit, &instance, &page.run).await?;
            let index = Index::new(&page.run, parts, totals.clone());
            let text = serde_json::to_string(&index).map_err(|e| fail(e.to_string()))?;
            target
                .put_manifest(
                    &format!("{prefix}{}", dehydrate::INDEX),
                    text.as_bytes(),
                    "application/json",
                )
                .await
                .map_err(|f| fail(format!("the manifest index: {f}")))?;
            let manifest = ManifestRef {
                bucket: target.bucket().to_string(),
                index: format!("{prefix}{}", dehydrate::INDEX),
                parts: index.parts.len() as u32,
                digest: index.digest.clone(),
            };
            put_json(
                &audit,
                &report_key,
                &report(checks, &totals, Some(manifest), None),
            )
            .await?;
        }
    }
    put_json(&audit, &progress_key, &done).await
}

/// Every page's part, in page order, from the summaries' custom metadata.
async fn parts(audit: &worker::Bucket, instance: &str, run: &str) -> Result<Vec<PartRef>> {
    let prefix = dehydrate::pages_prefix(instance, run);
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut list = audit
            .list()
            .prefix(prefix.clone())
            .limit(1000)
            .include(vec![Include::CustomMetadata]);
        if let Some(c) = &cursor {
            list = list.cursor(c);
        }
        let listed = list.execute().await?;
        for object in listed.objects() {
            let meta = object.custom_metadata().unwrap_or_default();
            if let (Some(name), Some(sha256), Some(lines)) = (
                meta.get("part"),
                meta.get("sha256"),
                meta.get("lines").and_then(|l| l.parse().ok()),
            ) {
                out.push(PartRef {
                    name: name.clone(),
                    sha256: sha256.clone(),
                    lines,
                });
            }
        }
        match listed.cursor().filter(|_| listed.truncated()) {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// An object's SHA-256: from its key or R2 checksum (`dehydrate::known_sha`), else by hashing
/// it when it is at most `dehydrate::HASH_MAX_BYTES`; `None` when it cannot be known.
async fn sha_of(data: &worker::Bucket, key: &str, size: u64) -> Result<Option<String>> {
    if let Some(sha) = dehydrate::known_sha(key, None) {
        return Ok(Some(sha));
    }
    let Some(head) = data.head(key).await? else {
        return Ok(None);
    };
    let checksum = head
        .checksum()
        .sha256
        .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
    if let Some(sha) = dehydrate::known_sha(key, checksum.as_deref()) {
        return Ok(Some(sha));
    }
    if size > dehydrate::HASH_MAX_BYTES {
        return Ok(None);
    }
    let Some(object) = data.get(key).execute().await? else {
        return Ok(None);
    };
    let Some(body) = object.body() else {
        return Ok(None);
    };
    let mut digest = Sha256::new();
    let mut read = 0u64;
    let mut stream = body.stream()?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        read += chunk.len() as u64;
        digest.update(&chunk);
    }
    Ok((read == size).then(|| format!("{:x}", digest.finalize())))
}
