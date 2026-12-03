//! Browse projection for live manifest sightings that prove payload bytes are stored.
//!
//! Source identity and names come from the manifest. Digest equality affects unique
//! statistics only. An archive member's ancestor is its original key and chain prefix,
//! so two occurrences of one nested ZIP never share a subtree.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    decide::Verdict,
    index::{Statement, batches, batches_with_conflict, proves_stored},
    manifest::{ManifestLine, line_id},
    metrics::Kind,
};

pub const MIGRATION: &str = "0008_data_browse";
pub const SCHEMA: &str = include_str!("browse.sql");
pub const ROOT: &str = "";

/// Upper limits keep one unusual object from expanding projection work without bound.
/// Exclusions are recorded in coverage instead of silently truncating source identifiers.
const MAX_FOLDER_DEPTH: usize = 32;
const MAX_ARCHIVE_DEPTH: usize = 32;
const MAX_FIELD_BYTES: usize = 16_384;

pub const BANDS: &[u64] = &[0, 1, 1_024, 1 << 20, 1 << 26, 1 << 30, 1 << 34, 1 << 37];

fn identity(label: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in std::iter::once(&label).chain(parts.iter()) {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub fn account_id(account: &str) -> String {
    identity("account", &[account])
}

pub fn bucket_id(account: &str, bucket: &str) -> String {
    identity("bucket", &[account, bucket])
}

fn occurrence(id: &str) -> String {
    identity("occurrence", &[id])
}

fn node(id: &str, parent: &str, name: &str, kind: &str, account: &str, bucket: &str) -> Vec<Value> {
    vec![
        json!(id),
        json!(parent),
        json!(name),
        json!(kind),
        json!(account),
        json!(bucket),
        Value::Null,
        Value::Null,
        Value::Null,
        json!(0),
    ]
}

struct Entry {
    nodes: Vec<Vec<Value>>,
    values: Option<Vec<Value>>,
}

fn project(line: &ManifestLine) -> Option<Entry> {
    let origin = &line.origin;
    let member = line.member.as_ref();
    let chain = member.map_or(&[][..], |m| &m.chain);
    let (key, account, bucket) = (&origin.key, &origin.account, &origin.bucket);
    if [key, account, bucket]
        .iter()
        .any(|s| s.len() > MAX_FIELD_BYTES)
        || chain.len() > MAX_ARCHIVE_DEPTH
        || member.is_some_and(|m| {
            chain.is_empty() || chain.len() != m.depth as usize || m.path.len() > MAX_FIELD_BYTES
        })
        || line.id != line_id(origin, chain)
    {
        return None;
    }

    let account_scope = account_id(account);
    let bucket_scope = bucket_id(account, bucket);
    let mut ancestors = vec![ROOT.to_owned(), account_scope.clone(), bucket_scope.clone()];
    let mut nodes = vec![
        node(&account_scope, ROOT, account, "account", account, ""),
        node(
            &bucket_scope,
            &account_scope,
            origin.mail.as_ref().map_or(bucket, |mail| &mail.mailbox),
            if origin.mail.is_some() {
                "mailbox"
            } else {
                "bucket"
            },
            account,
            bucket,
        ),
    ];
    let mut parent = bucket_scope;
    let mut name = key.as_str();
    let mut prefix_len = 0;
    while let Some((segment, rest)) = origin
        .mail
        .is_none()
        .then(|| name.split_once('/'))
        .flatten()
    {
        if nodes.len() >= MAX_FOLDER_DEPTH + 2 {
            return None;
        }
        prefix_len += segment.len() + 1;
        let folder = identity("folder", &[account, bucket, &key[..prefix_len]]);
        let mut row = node(&folder, &parent, segment, "folder", account, bucket);
        row[6] = json!(&key[..prefix_len]);
        nodes.push(row);
        ancestors.push(folder.clone());
        parent = folder;
        name = rest;
    }

    for prefix in 0..chain.len() {
        let archive = occurrence(&line_id(origin, &chain[..prefix]));
        let mut placeholder = node(
            &archive,
            &parent,
            if prefix == 0 { name } else { "" },
            if origin.mail.is_some() && prefix == 0 {
                "message"
            } else {
                "archive"
            },
            account,
            bucket,
        );
        placeholder[6] = json!(key);
        if prefix != 0 {
            placeholder[8] = json!(json!(chain[..prefix]).to_string());
        }
        placeholder[9] = json!(1);
        nodes.push(placeholder);
        ancestors.push(archive.clone());
        parent = archive;
    }

    let id = occurrence(&line.id);
    let kind = if origin.mail.is_some() && member.is_none() {
        "message"
    } else if line.kind == Kind::Archive {
        "archive"
    } else {
        "file"
    };
    let mut leaf = node(
        &id,
        &parent,
        member.map_or(name, |m| m.path.as_str()),
        kind,
        account,
        bucket,
    );
    leaf[6] = json!(key);
    if let Some(m) = member {
        leaf[7] = json!(m.path);
        leaf[8] = json!(json!(m.chain).to_string());
    }
    nodes.push(leaf);
    ancestors.push(id.clone());
    let values = if line.verdict == Verdict::NotKept {
        None
    } else {
        let size = i64::try_from(line.size).ok()?;
        let band = BANDS.iter().rposition(|&minimum| line.size >= minimum)?;
        Some(vec![
            json!(id),
            json!(line.id),
            json!(line.sha256),
            json!(size),
            json!(line.mime),
            json!(line.kind),
            json!(band),
            json!(json!(ancestors).to_string()),
        ])
    };
    Some(Entry { nodes, values })
}

pub fn ready_query() -> Statement {
    Statement {
        sql: "SELECT id FROM migrations WHERE id = ?".into(),
        params: vec![json!(MIGRATION)],
    }
}

pub fn part_query(part: &str) -> Statement {
    Statement {
        sql: "SELECT part FROM browse_parts WHERE part=?".into(),
        params: vec![json!(part)],
    }
}

/// Main D1 paths retain the legacy rowid cursor. The catalog is read separately for lineage.
pub fn indexed_file_paths(key: &str, by_sha: bool, cursor: i64, limit: usize) -> Statement {
    let field = if by_sha { "sha256" } else { "id" };
    Statement {
        sql: format!(
            "SELECT rowid AS position, id AS sighting, account, bucket, key, parent_sha256,
             member_path, member_index, depth, size, decision, reason, run, seen_ms
             FROM index_sightings WHERE {field}=? AND rowid>? ORDER BY rowid LIMIT ?"
        ),
        params: vec![json!(key), json!(cursor), json!(limit)],
    }
}

/// Catalog D1 paths keep a stable sighting cursor independently of index rowids.
pub fn projected_file_paths(key: &str, by_sha: bool, cursor: &str, limit: usize) -> Statement {
    let column = if by_sha { "sha256" } else { "sighting_id" };
    Statement {
        sql: format!(
            "SELECT e.sighting_id AS sighting, n.account, n.bucket, n.key, n.member_path,
                    e.size, n.member_chain, n.parent AS browse_parent, e.sha256,
                    'projected_manifest' AS evidence
             FROM browse_entries e JOIN browse_nodes n ON n.id=e.id
             WHERE e.{column}=? AND e.sighting_id>? ORDER BY e.sighting_id LIMIT ?"
        ),
        params: vec![json!(key), json!(cursor), json!(limit)],
    }
}

/// Catalog lineage for one page of main D1 sightings.
pub fn indexed_file_lineage(sightings: &[&str]) -> Statement {
    Statement {
        sql: "SELECT e.sighting_id AS sighting, n.member_chain, n.parent AS browse_parent
              FROM browse_entries e LEFT JOIN browse_nodes n ON n.id=e.id
              WHERE e.sighting_id IN (SELECT value FROM json_each(?))"
            .into(),
        params: vec![json!(sightings)],
    }
}

/// Main D1 identities for one catalog page; use the hash as well as the sighting to deduplicate.
pub fn projected_file_index_identities(sightings: &[&str]) -> Statement {
    Statement {
        sql: "SELECT id, sha256 FROM index_sightings WHERE id IN (SELECT value FROM json_each(?))"
            .into(),
        params: vec![json!(sightings)],
    }
}

/// Project a complete manifest part. Use `project_lines` and `mark_part` separately
/// when the coordinator checkpoints bounded slices of one part.
pub fn apply_part(part: &str, lines: &[ManifestLine], dry_run: bool) -> Vec<Statement> {
    let (mut statements, omitted) = project_lines(lines, dry_run);
    statements.push(mark_part(part, omitted));
    statements
}

/// Project a slice without claiming coverage of the whole part. Entry and node keys make
/// retries safe, including a replay interleaved with the live stream.
pub fn project_lines(lines: &[ManifestLine], dry_run: bool) -> (Vec<Statement>, usize) {
    let mut nodes = std::collections::BTreeMap::new();
    let mut entries = Vec::new();
    let mut omitted = 0;
    if !dry_run {
        for line in lines.iter().filter(|line| {
            proves_stored(line) || line.verdict == Verdict::NotKept && line.kind == Kind::Archive
        }) {
            if let Some(entry) = project(line) {
                for row in entry.nodes {
                    let id = row[0].as_str().unwrap_or_default().to_owned();
                    use std::collections::btree_map::Entry;
                    match nodes.entry(id) {
                        Entry::Vacant(entry) => {
                            entry.insert(row);
                        }
                        Entry::Occupied(mut entry) if entry.get()[9] == 1 && row[9] == 0 => {
                            entry.insert(row);
                        }
                        Entry::Occupied(_) => {}
                    }
                }
                entries.extend(entry.values);
            } else {
                omitted += 1;
            }
        }
    }
    let mut out = batches_with_conflict(
        "browse_nodes",
        "id, parent, name, kind, account, bucket, key, member_path, member_chain, synthetic",
        10,
        nodes.into_values().collect(),
        "(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, member_path=excluded.member_path, \
         synthetic=0 WHERE browse_nodes.synthetic=1 AND excluded.synthetic=0",
    );
    out.extend(batches(
        "browse_entries",
        "id, sighting_id, sha256, size, mime, kind, band, scopes",
        8,
        entries,
    ));
    (out, omitted)
}

/// Mark a fully processed part once, with the total exclusion count across all slices.
pub fn mark_part(part: &str, omitted: usize) -> Statement {
    Statement {
        sql: "INSERT OR IGNORE INTO browse_parts(part, omitted) VALUES (?, ?)".into(),
        params: vec![json!(part), json!(omitted)],
    }
}

const NODE_COLUMNS: &str = "n.id,n.name,n.kind,n.account,n.bucket,n.key,n.member_path,n.member_chain, n.synthetic AS lineage_placeholder,e.sha256,e.size, COALESCE(t.child_count,0) AS child_count,COALESCE(t.logical_files,0) AS logical_files, COALESCE(t.logical_bytes,0) AS logical_bytes,COALESCE(t.unique_bytes,0) AS unique_bytes";
const NODE_JOINS: &str =
    "LEFT JOIN browse_entries e ON e.id=n.id LEFT JOIN browse_totals t ON t.scope=n.id";

pub fn node_query(id: &str) -> Statement {
    Statement {
        sql: "SELECT id,parent,name,kind,account,bucket FROM browse_nodes WHERE id=?".into(),
        params: vec![json!(id)],
    }
}

pub fn tree_query(scope: &str, after: Option<(&str, &str)>, limit: u32) -> Statement {
    let mut params = vec![json!(scope)];
    let cursor = match after {
        Some((name, id)) => {
            params.extend([json!(name), json!(id)]);
            "AND (n.name,n.id) > (?,?)"
        }
        None => "",
    };
    params.push(json!(limit));
    Statement {
        sql: format!(
            "SELECT {NODE_COLUMNS} FROM browse_nodes n {NODE_JOINS} \
             WHERE n.parent=? {cursor} ORDER BY n.name,n.id LIMIT ?"
        ),
        params,
    }
}

pub fn summary_query(scope: &str) -> Statement {
    Statement {
        sql: "SELECT logical_files,logical_bytes,unique_payloads,unique_bytes,child_count \
              FROM browse_totals WHERE scope=?"
            .into(),
        params: vec![json!(scope)],
    }
}

pub fn facets_query(scope: &str, dimension: &str, limit: u32) -> Statement {
    Statement {
        sql: "SELECT name,files,bytes FROM browse_facets WHERE scope=? AND dimension=? \
              ORDER BY files DESC,name LIMIT ?"
            .into(),
        params: vec![json!(scope), json!(dimension), json!(limit)],
    }
}

pub fn largest_query(scope: &str, limit: u32) -> Statement {
    Statement {
        sql: format!(
            "SELECT {NODE_COLUMNS} FROM browse_sizes s JOIN browse_nodes n ON n.id=s.id {NODE_JOINS} \
             WHERE s.scope=? ORDER BY s.size DESC,s.id LIMIT ?"
        ),
        params: vec![json!(scope), json!(limit)],
    }
}

pub fn top_query(scope: &str, kind: &str, limit: u32) -> Statement {
    Statement {
        sql: format!(
            "SELECT {NODE_COLUMNS} FROM browse_nodes n {NODE_JOINS} \
             WHERE n.parent=?1 AND (n.kind=?2 OR (?2='bucket' AND n.kind='mailbox')) ORDER BY n.logical_bytes DESC,n.id LIMIT ?3"
        ),
        params: vec![json!(scope), json!(kind), json!(limit)],
    }
}

pub fn global_top_query(kind: &str, limit: u32) -> Statement {
    Statement {
        sql: format!(
            "SELECT {NODE_COLUMNS} FROM browse_nodes n {NODE_JOINS} \
             WHERE n.kind=?1 OR (?1='bucket' AND n.kind='mailbox') ORDER BY n.logical_bytes DESC,n.id LIMIT ?2"
        ),
        params: vec![json!(kind), json!(limit)],
    }
}

pub fn account_top_query(account: &str, kind: &str, limit: u32) -> Statement {
    Statement {
        sql: format!(
            "SELECT {NODE_COLUMNS} FROM browse_nodes n {NODE_JOINS} \
             WHERE n.account=? AND n.kind=? ORDER BY n.logical_bytes DESC,n.id LIMIT ?"
        ),
        params: vec![json!(account), json!(kind), json!(limit)],
    }
}

pub fn coverage_query() -> Statement {
    Statement {
        sql: "SELECT parts,omitted FROM browse_coverage WHERE id=1".into(),
        params: vec![],
    }
}
