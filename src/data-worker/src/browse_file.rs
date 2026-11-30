use pigeon_ingest::{browse_call, container_job, index::Statement};
use serde_json::{Value, json};
use worker::{Env, Result};

use crate::store::rows;

const PATH_COLUMNS: &str = "s.id AS sighting, s.account, s.bucket, s.key, s.parent_sha256, \
    s.member_path, s.member_index, s.depth, s.size, s.decision, s.reason, s.run, s.seen_ms, \
    n.member_chain, n.parent AS browse_parent";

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

fn path_statement(field: &str, id: &str, cursor: &str, limit: usize) -> Statement {
    select(
        format!(
            "SELECT {PATH_COLUMNS} FROM index_sightings s \
             LEFT JOIN browse_entries e ON e.sighting_id=s.id \
             LEFT JOIN browse_nodes n ON n.id=e.id \
             WHERE s.{field}=? AND s.id>? ORDER BY s.id LIMIT ?"
        ),
        vec![json!(id), json!(cursor), json!(limit)],
    )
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
    rows(
        env,
        &select(
            format!(
                "SELECT e.sighting_id AS sighting, n.account, n.bucket, n.key, n.member_path,
                        e.size, n.member_chain, n.parent AS browse_parent,
                        'projected_manifest' AS evidence
                 FROM browse_entries e JOIN browse_nodes n ON n.id=e.id
                 WHERE e.{column}=? AND e.sighting_id>? ORDER BY e.sighting_id LIMIT ?"
            ),
            vec![json!(value), json!(cursor), json!(limit)],
        ),
    )
    .await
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
        sighting = rows(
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
        metadata = rows(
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

    let (query, cursor_field) = match view {
        "paths" => {
            if !cursor.is_empty() && !browse_call::sha256(cursor) {
                return Err(invalid("Use the previous paths cursor."));
            }
            if hash.is_empty() {
                (path_statement("id", id, cursor, limit + 1), "sighting")
            } else {
                (
                    path_statement("sha256", hash, cursor, limit + 1),
                    "sighting",
                )
            }
        }
        "runs" => {
            if !cursor.is_empty() && !container_job::valid_run(cursor) {
                return Err(invalid("Use the previous runs cursor."));
            }
            let (field, value) = if hash.is_empty() {
                ("id", id)
            } else {
                ("sha256", hash)
            };
            let query = select(
                format!(
                    "SELECT DISTINCT run FROM index_sightings WHERE {field}=? AND run>? ORDER BY run LIMIT ?"
                ),
                vec![json!(value), json!(cursor), json!(limit + 1)],
            );
            (query, "run")
        }
        _ => {
            let (other, kind) = transform_cursor(cursor)
                .ok_or_else(|| invalid("Use the previous transform cursor."))?;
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
            (query, "other")
        }
    };
    let mut items = rows(env, &query).await?;
    if view == "paths" {
        items.extend(projected_paths(env, hash, id, cursor, limit + 1).await?);
        items.sort_by(|left, right| left["sighting"].as_str().cmp(&right["sighting"].as_str()));
        items.dedup_by(|left, right| left["sighting"] == right["sighting"]);
    } else if view == "runs" {
        let key = if hash.is_empty() { id } else { hash };
        items.extend(
            rows(
                env,
                &pigeon_ingest::browse_run::file_runs(key, !hash.is_empty(), cursor, limit + 1),
            )
            .await?,
        );
        items.sort_by(|left, right| left["run"].as_str().cmp(&right["run"].as_str()));
        items.dedup();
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
    let next_cursor = (items.len() > take).then(|| {
        items.truncate(take);
        let last = &items[take - 1];
        let position = last[cursor_field].as_str().unwrap_or_default();
        if cursor_field == "other" {
            format!("{position}.{}", last["kind"].as_str().unwrap_or_default())
        } else {
            position.to_owned()
        }
    });
    if view == "paths" {
        for item in &mut items {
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
            "runs":"live runs represented by indexed sightings or projected manifest entries; retained run parts may provide additional history",
            "archive_lineage":"exact member chain when projected; parent SHA, path, index and depth are available from older sightings"
        }
    }))
}
