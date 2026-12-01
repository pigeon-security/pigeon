use std::collections::HashMap;

use pigeon_ingest::{browse_call, container_job, index::Statement};
use serde_json::{Value, json};
use worker::{Env, Result};

use crate::store::{catalog_rows, rows};

const PATH_COLUMNS: &str = "s.rowid AS position, s.id AS sighting, s.account, s.bucket, s.key, s.parent_sha256, \
    s.member_path, s.member_index, s.depth, s.size, s.decision, s.reason, s.run, s.seen_ms";

fn invalid(message: &str) -> worker::Error {
    worker::Error::RustError(message.into())
}

fn select(sql: impl Into<String>, params: Vec<Value>) -> Statement {
    Statement {
        sql: sql.into(),
        params,
    }
}

fn identifier(body: &Value) -> Result<(bool, &str)> {
    match (body.get("sha256"), body.get("sighting")) {
        (Some(id), None) | (None, Some(id)) => id
            .as_str()
            .filter(|id| browse_call::sha256(id))
            .map(|id| (body.get("sha256").is_some(), id))
            .ok_or_else(|| invalid("Expected a 64-character lowercase digest or sighting ID.")),
        _ => Err(invalid("Choose either a SHA-256 or sighting ID.")),
    }
}

fn path_statement(field: &str, id: &str, cursor: i64, limit: usize) -> Statement {
    select(
        format!(
            "SELECT {PATH_COLUMNS} FROM index_sightings s \
             WHERE s.{field}=? AND s.rowid>? ORDER BY s.rowid LIMIT ?"
        ),
        vec![json!(id), json!(cursor), json!(limit)],
    )
}

fn sighting_keys(items: &[Value]) -> Value {
    // D1 accepts a JSON array as a single bound parameter. Only page-sized batches reach here.
    let ids = items
        .iter()
        .filter_map(|item| item["sighting"].as_str())
        .collect::<Vec<_>>();
    Value::String(json!(ids).to_string())
}

async fn enrich_indexed_paths(env: &Env, items: &mut [Value]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let projected = catalog_rows(
        env,
        &select(
            "SELECT e.sighting_id AS sighting, n.member_chain, n.parent AS browse_parent
         FROM browse_entries e LEFT JOIN browse_nodes n ON n.id=e.id
         WHERE e.sighting_id IN (SELECT value FROM json_each(?))",
            vec![sighting_keys(items)],
        ),
    )
    .await?;
    let projected: HashMap<_, _> = projected
        .iter()
        .filter_map(|row| row["sighting"].as_str().map(|id| (id, row)))
        .collect();
    for item in items {
        let found = item["sighting"].as_str().and_then(|id| projected.get(id));
        item["member_chain"] = found.map_or(Value::Null, |row| row["member_chain"].clone());
        item["browse_parent"] = found.map_or(Value::Null, |row| row["browse_parent"].clone());
    }
    Ok(())
}

async fn projected_paths(
    env: &Env,
    hash: &str,
    id: &str,
    cursor: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    let (column, value) = if hash.is_empty() {
        ("sighting_id", id)
    } else {
        ("sha256", hash)
    };
    let mut items = catalog_rows(
        env,
        &select(
            format!(
                "SELECT e.sighting_id AS sighting, n.account, n.bucket, n.key, n.member_path,
                        e.size, n.member_chain, n.parent AS browse_parent, e.sha256,
                        'projected_manifest' AS evidence
                 FROM browse_entries e JOIN browse_nodes n ON n.id=e.id
                 WHERE e.{column}=? AND e.sighting_id>? ORDER BY e.sighting_id LIMIT ?"
            ),
            vec![json!(value), json!(cursor), json!(limit)],
        ),
    )
    .await?;
    if items.is_empty() {
        return Ok(items);
    }
    let indexed = rows(
        env,
        &select(
            "SELECT id, sha256 FROM index_sightings WHERE id IN (SELECT value FROM json_each(?))",
            vec![sighting_keys(&items)],
        ),
    )
    .await?;
    let indexed: HashMap<_, _> = indexed
        .iter()
        .filter_map(|row| Some((row["id"].as_str()?, row["sha256"].as_str()?)))
        .collect();
    for item in &mut items {
        if let Some(object) = item.as_object_mut() {
            let same_hash = object
                .get("sighting")
                .and_then(Value::as_str)
                .and_then(|id| indexed.get(id))
                .is_some_and(|hash| object.get("sha256").and_then(Value::as_str) == Some(*hash));
            object.remove("sha256");
            object.insert(
                "indexed_sighting".into(),
                if same_hash {
                    object["sighting"].clone()
                } else {
                    Value::Null
                },
            );
        }
    }
    Ok(items)
}

fn transform_cursor(text: &str) -> Option<(&str, &str)> {
    if text.is_empty() {
        return Some(("", ""));
    }
    text.split_once('.').filter(|(id, kind)| {
        let id = id.strip_prefix("sighting:").unwrap_or(id);
        browse_call::sha256(id) && matches!(*kind, "transform_exact" | "transform_ambiguous")
    })
}

pub(crate) async fn file(env: &Env, body: Value) -> Result<Value> {
    let (by_sha, id) = identifier(&body)?;
    let view = body
        .get("view")
        .map_or(Some("paths"), Value::as_str)
        .filter(|view| matches!(*view, "paths" | "runs" | "transforms" | "originals"))
        .ok_or_else(|| invalid("Unknown file detail view."))?;
    let cursor = body
        .get("cursor")
        .map_or(Some(""), Value::as_str)
        .ok_or_else(|| invalid("Use the previous page cursor."))?;
    let limit = body
        .get("limit")
        .map_or(Some(25), Value::as_u64)
        .filter(|limit| (1..=50).contains(limit))
        .ok_or_else(|| invalid("File page size must be 1 through 50."))? as usize;

    let mut sighting = if by_sha {
        None
    } else {
        rows(
            env,
            &select(
                "SELECT sha256 FROM index_sightings WHERE id=?",
                vec![json!(id)],
            ),
        )
        .await?
        .into_iter()
        .next()
    };
    if !by_sha && sighting.is_none() {
        sighting = catalog_rows(
            env,
            &select(
                "SELECT sha256 FROM browse_entries WHERE sighting_id=?",
                vec![json!(id)],
            ),
        )
        .await?
        .into_iter()
        .next();
    }
    if !by_sha && sighting.is_none() {
        return Ok(json!({"found":false,"coverage":"indexed_and_projected_sightings"}));
    }
    let hash = if by_sha {
        id
    } else {
        sighting
            .as_ref()
            .and_then(|row| row["sha256"].as_str())
            .unwrap_or_default()
    };
    let mut metadata = if hash.is_empty() {
        None
    } else {
        rows(env, &select(
            "SELECT sha256, size, mime, kind, first_run, first_seen_ms FROM index_blobs WHERE sha256=?",
            vec![json!(hash)],
        )).await?.into_iter().next()
    };
    if metadata.is_none() && !hash.is_empty() {
        metadata = catalog_rows(
            env,
            &select(
                "SELECT sha256,size,mime,kind,'projected_manifest' AS evidence
             FROM browse_entries WHERE sha256=? ORDER BY sighting_id LIMIT 1",
                vec![json!(hash)],
            ),
        )
        .await?
        .into_iter()
        .next();
    }
    if by_sha
        && metadata.is_none()
        && rows(
            env,
            &select(
                "SELECT id FROM index_sightings WHERE sha256=? LIMIT 1",
                vec![json!(hash)],
            ),
        )
        .await?
        .is_empty()
    {
        return Ok(json!({"found":false,"coverage":"indexed_and_projected_sightings"}));
    }

    let projected_cursor = cursor.strip_prefix("projected:");
    let (query, mut cursor_field) = match view {
        "paths" => {
            if let Some(after) = projected_cursor {
                if !after.is_empty() && !browse_call::sha256(after) {
                    return Err(invalid("Use the previous paths cursor."));
                }
                (None, "sighting")
            } else {
                let after = if cursor.is_empty() {
                    0
                } else {
                    cursor
                        .strip_prefix("indexed:")
                        .and_then(|value| value.parse::<i64>().ok())
                        .filter(|value| *value > 0)
                        .ok_or_else(|| invalid("Use the previous paths cursor."))?
                };
                let (field, value) = if hash.is_empty() {
                    ("id", id)
                } else {
                    ("sha256", hash)
                };
                (
                    Some(path_statement(field, value, after, limit + 1)),
                    "position",
                )
            }
        }
        "runs" => {
            if !cursor.is_empty() && !container_job::valid_run(cursor) {
                return Err(invalid("Use the previous runs cursor."));
            }
            let key = if hash.is_empty() { id } else { hash };
            (
                Some(pigeon_ingest::browse_run::file_runs(
                    key,
                    !hash.is_empty(),
                    cursor,
                    limit + 1,
                )),
                "run",
            )
        }
        _ => {
            let (other, kind) = transform_cursor(cursor)
                .ok_or_else(|| invalid("Use the previous transform cursor."))?;
            if view == "originals" && rows(env, &select(
                "SELECT 1 FROM sqlite_master WHERE type='index' AND name='browse_hint_reverse'",
                vec![],
            )).await?.is_empty() {
                return Ok(json!({
                    "found":true, "sha256":(!hash.is_empty()).then_some(hash), "file":metadata,
                    "view":view, "entries":[], "next_cursor":null,
                    "coverage":{"transform_originals":"reverse_index_unavailable; browse forward transforms on a known original"}
                }));
            }
            let (from, to) = if view == "originals" {
                ("b", "a")
            } else {
                ("a", "b")
            };
            let target = if hash.is_empty() {
                format!("sighting:{id}")
            } else {
                hash.into()
            };
            let query = select(
                format!(
                    "SELECT {to} AS other, kind, score, run FROM index_hints \
                     WHERE {from}=? AND ({to}, kind)>(?, ?) AND kind IN ('transform_exact','transform_ambiguous') \
                     ORDER BY {to}, kind LIMIT ?"
                ),
                vec![json!(target), json!(other), json!(kind), json!(limit + 1)],
            );
            (Some(query), "other")
        }
    };
    let mut items = match query {
        Some(query) if view == "runs" => catalog_rows(env, &query).await?,
        Some(query) => rows(env, &query).await?,
        None => {
            projected_paths(
                env,
                hash,
                id,
                projected_cursor.unwrap_or_default(),
                limit + 1,
            )
            .await?
        }
    };
    if cursor_field == "position" && items.is_empty() {
        items = projected_paths(env, hash, id, "", limit + 1).await?;
        cursor_field = "sighting";
    }
    if cursor_field == "position" {
        enrich_indexed_paths(env, &mut items).await?;
    }
    let mut page_bytes = 0;
    let take = items
        .iter()
        .take(limit)
        .take_while(|item| {
            page_bytes += item.to_string().len() + 1;
            page_bytes < browse_call::MAX_RESPONSE - 8 * 1024
        })
        .count();
    if take == 0 && !items.is_empty() {
        return Err(invalid(
            "An indexed path exceeds the metadata response size limit.",
        ));
    }
    let next_cursor = if items.len() > take {
        items.truncate(take);
        let last = &items[take - 1];
        Some(match cursor_field {
            "other" => format!(
                "{}.{}",
                last["other"].as_str().unwrap_or_default(),
                last["kind"].as_str().unwrap_or_default()
            ),
            "position" => format!("indexed:{}", last["position"].as_i64().unwrap_or_default()),
            "sighting" => format!(
                "projected:{}",
                last["sighting"].as_str().unwrap_or_default()
            ),
            _ => last[cursor_field].as_str().unwrap_or_default().to_owned(),
        })
    } else if cursor_field == "position" {
        Some("projected:".into())
    } else {
        None
    };
    if view == "paths" {
        items.retain(|item| item["indexed_sighting"].is_null());
        for item in &mut items {
            if let Some(object) = item.as_object_mut() {
                object.remove("position");
                object.remove("indexed_sighting");
            }
            let chain = item["member_chain"]
                .as_str()
                .and_then(|chain| serde_json::from_str::<Value>(chain).ok())
                .unwrap_or(Value::Null);
            item["member_chain"] = chain;
        }
    }
    Ok(json!({
        "found":true,
        "sha256": (!hash.is_empty()).then_some(hash),
        "file": metadata,
        "view":view,
        "entries":items,
        "next_cursor":next_cursor,
        "coverage":{
            "paths":"indexed and projected sightings",
            "runs":"live runs represented by projected manifest entries; original blob metadata may also identify its first run",
            "archive_lineage":"exact member chain when projected; parent SHA, path, index and depth are available from older sightings"
        }
    }))
}
