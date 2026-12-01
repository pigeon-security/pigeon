//! Read-only projected views for original source paths and archive occurrences.

use pigeon_ingest::{browse, manifest::ManifestLine};
use serde::Deserialize;
use serde_json::{Value, json};
use worker::{Env, Result};

use crate::{fail, store};

const PAGE_LIMIT: u32 = 100;
const STATS_LIMIT: u32 = 20;
const PAGE_BYTES: usize = 384 * 1024;
const LIVE_SLICE_LINES: usize = 200;
const WRITE_BATCH: usize = 40;

#[derive(Deserialize)]
struct Input {
    account: Option<String>,
    bucket: Option<String>,
    parent: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
}

async fn row(env: &Env, statement: pigeon_ingest::index::Statement) -> Result<Option<Value>> {
    Ok(store::catalog_rows(env, &statement)
        .await?
        .into_iter()
        .next())
}

/// The queue retries failed writes. The R2 manifest remains the replay source if delivery
/// exhausts its retries or a managed upload's inline indexing attempt fails.
pub(crate) async fn live_part(
    env: &Env,
    key: &str,
    lines: &[ManifestLine],
    dry_run: bool,
    malformed: usize,
) -> Result<()> {
    if row(env, browse::ready_query()).await?.is_none()
        || row(env, browse::part_query(key)).await?.is_some()
    {
        return Ok(());
    }

    let mut omitted = malformed;
    if !dry_run {
        for slice in lines.chunks(LIVE_SLICE_LINES) {
            let (statements, skipped) = browse::project_lines(slice, false);
            let mut statements = statements.into_iter();
            loop {
                let batch: Vec<_> = statements.by_ref().take(WRITE_BATCH).collect();
                if batch.is_empty() {
                    break;
                }
                store::catalog_batch(env, batch).await?;
            }
            omitted += skipped;
        }
    }
    store::catalog_batch(env, vec![browse::mark_part(key, omitted)]).await
}

fn valid_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn request(env: &Env, value: Value) -> Result<(Input, String, Value)> {
    let input: Input = serde_json::from_value(value).map_err(|_| fail("Invalid browse scope"))?;
    if input.bucket.is_some() && input.account.is_none() {
        return Err(fail("A browse bucket requires its source account"));
    }
    if input.account.as_ref().is_some_and(|s| s.len() > 16_384)
        || input.bucket.as_ref().is_some_and(|s| s.len() > 16_384)
        || input.parent.as_deref().is_some_and(|s| !valid_id(s))
        || input.cursor.as_deref().is_some_and(|s| !valid_id(s))
        || input.limit.is_some_and(|n| !(1..=PAGE_LIMIT).contains(&n))
    {
        return Err(fail("Invalid browse scope, cursor or limit"));
    }
    if row(env, browse::ready_query()).await?.is_none() {
        return Err(fail("Apply the Data browse migration before browsing"));
    }
    let inferred = match (&input.account, &input.bucket) {
        (Some(account), Some(bucket)) => browse::bucket_id(account, bucket),
        (Some(account), None) => browse::account_id(account),
        _ => browse::ROOT.into(),
    };
    let scope = input.parent.clone().unwrap_or(inferred);
    if scope.is_empty() {
        return Ok((input, scope, json!({"kind":"root"})));
    }
    let node = row(env, browse::node_query(&scope))
        .await?
        .ok_or_else(|| fail("Browse scope was not found"))?;
    if input
        .account
        .as_deref()
        .is_some_and(|s| node["account"] != s)
        || input.bucket.as_deref().is_some_and(|s| node["bucket"] != s)
    {
        return Err(fail(
            "Browse parent does not belong to the requested source",
        ));
    }
    Ok((input, scope, node))
}

async fn summary(env: &Env, scope: &str) -> Result<Value> {
    Ok(row(env, browse::summary_query(scope)).await?.unwrap_or_else(|| {
        json!({"logical_files":0,"logical_bytes":0,"unique_payloads":0,"unique_bytes":0,"child_count":0})
    }))
}

async fn coverage(env: &Env) -> Result<Value> {
    let row = row(env, browse::coverage_query())
        .await?
        .unwrap_or_default();
    Ok(json!({
        "basis": "stored sightings from projected live manifests",
        "complete_source_inventory": false,
        "projected_parts": row["parts"].as_u64().unwrap_or(0),
        "omitted_sightings": row["omitted"].as_u64().unwrap_or(0),
        "historical": "Earlier payloads appear only after their retained manifests are projected"
    }))
}

fn decode_chains(entries: &mut [Value]) {
    for entry in entries {
        if let Some(chain) = entry["member_chain"].as_str() {
            entry["member_chain"] = serde_json::from_str(chain).unwrap_or_default();
        }
    }
}

// Large archive paths can make a short row count unsuitable as a response size limit.
// Always return at least one bounded stored row so a continuation can advance.
fn response_page(entries: &mut Vec<Value>, limit: usize) -> bool {
    let mut bytes = 0usize;
    let keep = entries
        .iter()
        .take(limit)
        .enumerate()
        .take_while(|(index, entry)| {
            bytes += entry.to_string().len() + 1;
            *index == 0 || bytes <= PAGE_BYTES
        })
        .count();
    let truncated = entries.len() > keep;
    entries.truncate(keep);
    truncated
}

pub(crate) async fn tree(env: &Env, body: Value) -> Result<Value> {
    let (input, scope, _) = request(env, body).await?;
    let limit = input.limit.unwrap_or(50);
    let after = match input.cursor {
        Some(id) => {
            let node = row(env, browse::node_query(&id))
                .await?
                .filter(|n| n["parent"] == scope)
                .ok_or_else(|| fail("Browse cursor does not belong to the requested parent"))?;
            Some((node["name"].as_str().unwrap_or_default().to_owned(), id))
        }
        None => None,
    };
    let after = after
        .as_ref()
        .map(|(name, id)| (name.as_str(), id.as_str()));
    let mut entries =
        store::catalog_rows(env, &browse::tree_query(&scope, after, limit + 1)).await?;
    decode_chains(&mut entries);
    let next_cursor = if response_page(&mut entries, limit as usize) {
        entries.last().map(|entry| entry["id"].clone())
    } else {
        None
    };
    Ok(json!({
        "scope": scope,
        "entries": entries,
        "next_cursor": next_cursor,
        "summary": summary(env, &scope).await?,
        "coverage": coverage(env).await?
    }))
}

pub(crate) async fn stats(env: &Env, body: Value) -> Result<Value> {
    let (input, scope, node) = request(env, body).await?;
    let kind = node["kind"].as_str().unwrap_or_default();
    if input.cursor.is_some() {
        return Err(fail("Browse statistics do not accept a cursor"));
    }
    let limit = input.limit.unwrap_or(STATS_LIMIT);
    let mut mime =
        store::catalog_rows(env, &browse::facets_query(&scope, "mime", limit + 1)).await?;
    let mime_truncated = response_page(&mut mime, limit as usize);
    let kinds = store::catalog_rows(env, &browse::facets_query(&scope, "kind", 8)).await?;
    let bands = store::catalog_rows(
        env,
        &browse::facets_query(&scope, "size", browse::BANDS.len() as u32),
    )
    .await?;
    let histogram: Vec<_> = browse::BANDS
        .iter()
        .enumerate()
        .map(|(i, minimum)| {
            let label = i.to_string();
            let band = bands.iter().find(|value| value["name"] == label);
            json!({
                "min_inclusive": minimum,
                "max_exclusive": browse::BANDS.get(i + 1),
                "files": band.and_then(|row| row["files"].as_u64()).unwrap_or(0),
                "bytes": band.and_then(|row| row["bytes"].as_u64()).unwrap_or(0),
            })
        })
        .collect();
    let mut largest = store::catalog_rows(env, &browse::largest_query(&scope, limit + 1)).await?;
    decode_chains(&mut largest);
    let largest_truncated = response_page(&mut largest, limit as usize);
    let folders_query = match kind {
        "root" => browse::global_top_query("folder", limit + 1),
        "account" => browse::account_top_query(
            node["account"].as_str().unwrap_or_default(),
            "folder",
            limit + 1,
        ),
        _ => browse::top_query(&scope, "folder", limit + 1),
    };
    let mut top_folders = store::catalog_rows(env, &folders_query).await?;
    let top_folders_truncated = response_page(&mut top_folders, limit as usize);
    let mut sources = match kind {
        "root" => store::catalog_rows(env, &browse::global_top_query("bucket", limit + 1)).await?,
        "account" => {
            store::catalog_rows(env, &browse::top_query(&scope, "bucket", limit + 1)).await?
        }
        _ => vec![],
    };
    let sources_truncated = response_page(&mut sources, limit as usize);
    Ok(json!({
        "scope": scope,
        "summary": summary(env, &scope).await?,
        "mime": mime,
        "mime_truncated": mime_truncated,
        "kinds": kinds,
        "histogram": histogram,
        "largest": largest,
        "largest_truncated": largest_truncated,
        "top_folders": top_folders,
        "top_folders_truncated": top_folders_truncated,
        "sources": sources,
        "sources_truncated": sources_truncated,
        "coverage": coverage(env).await?
    }))
}
