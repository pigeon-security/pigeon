//! Read-only measurement of the Data schema. Queries return counts and sizes, never row values.

use serde::Serialize;
use serde_json::{Value, json};

use crate::{datastore::LEGACY_CATALOG_TABLES, index::Statement};

pub const PAGE_PRAGMAS: [&str; 3] = [
    "PRAGMA page_count",
    "PRAGMA page_size",
    "PRAGMA freelist_count",
];
pub const PAGE_FIELDS: [&str; 3] = ["page_count", "page_size", "freelist_count"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PageStats {
    pub page_count: u64,
    pub page_size: u64,
    pub freelist_count: u64,
    pub used_bytes: u64,
}

impl PageStats {
    pub fn validated(
        allocated_bytes: u64,
        page_count: u64,
        page_size: u64,
        freelist_count: u64,
    ) -> Option<Self> {
        if freelist_count >= page_count
            || !(512..=65_536).contains(&page_size)
            || !page_size.is_power_of_two()
            || page_count.checked_mul(page_size)? != allocated_bytes
        {
            return None;
        }
        Some(Self {
            page_count,
            page_size,
            freelist_count,
            used_bytes: page_count
                .checked_sub(freelist_count)?
                .checked_mul(page_size)?,
        })
    }
}

const DATA_TABLES: &[&str] = &[
    "migrations",
    "items",
    "sightings",
    "emails",
    "email_deliveries",
    "config",
    "backup_progress",
    "ingest_grants",
    "ingest_multipart",
    "index_blobs",
    "index_sightings",
    "index_hints",
    "index_runs",
    "index_applied",
    "archive_deletions",
    "archive_delete_jobs",
    "archive_delete_audit",
    "browse_history_parts",
    "browse_run_names",
    "browse_history_entries",
];

pub fn table_names() -> impl Iterator<Item = &'static str> {
    DATA_TABLES.iter().chain(LEGACY_CATALOG_TABLES).copied()
}

pub fn known_table(table: &str) -> bool {
    table_names().any(|known| known == table)
}

/// List only names compiled into the Data Worker, even if the schema contains other tables.
pub fn present_tables_query() -> Statement {
    let params: Vec<_> = table_names().map(|table| json!(table)).collect();
    Statement {
        sql: format!(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name IN ({}) ORDER BY name",
            vec!["?"; params.len()].join(", ")
        ),
        params,
    }
}

pub fn columns_query(table: &str) -> Option<Statement> {
    known_table(table).then(|| Statement {
        sql: format!(r#"PRAGMA table_info("{table}")"#),
        params: Vec::new(),
    })
}

const SAMPLE_ROWS: u64 = 32;
pub const COUNT_LIMIT: u64 = 100_000;

/// The length of TEXT in bytes and the length of BLOBs, with an 8-byte approximation for
/// numeric values. Storage overhead, indexes and free space are outside this estimate.
pub fn sample_query(table: &str, columns: &[&str], count_all: bool) -> Option<Statement> {
    if !known_table(table)
        || columns.is_empty()
        || !columns.iter().all(|column| {
            !column.is_empty()
                && column
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return None;
    }
    let width: Vec<_> = columns
        .iter()
        .map(|column| {
            let name = format!("\"{column}\"");
            format!(
                "CASE typeof({name}) WHEN 'null' THEN 0 WHEN 'integer' THEN 8 \
                 WHEN 'real' THEN 8 ELSE length(CAST({name} AS BLOB)) END"
            )
        })
        .collect();
    let count_from = if count_all {
        format!("\"{table}\"")
    } else {
        format!("(SELECT 1 FROM \"{table}\" LIMIT {COUNT_LIMIT})")
    };
    Some(Statement {
        sql: format!(
            "SELECT (SELECT COUNT(*) FROM {count_from}) AS row_count, \
             COUNT(*) AS sample_rows, COALESCE(SUM(payload_bytes), 0) AS sample_payload_bytes \
             FROM (SELECT {} AS payload_bytes FROM \"{table}\" LIMIT {SAMPLE_ROWS})",
            width.join(" + ")
        ),
        params: Vec::new(),
    })
}

/// Below this allocation, a physical walk of the B-trees is also bounded. Larger
/// databases use the row and payload probes, even if the SQLite build enables dbstat.
pub const DBSTAT_MAX_ALLOCATED_BYTES: u64 = 16 * 1024 * 1024;

pub fn dbstat_query() -> Statement {
    let params: Vec<_> = table_names().map(|table| json!(table)).collect();
    Statement {
        sql: format!(
            "SELECT s.tbl_name AS table_name, \
             SUM(CASE WHEN s.type = 'table' THEN d.pgsize ELSE 0 END) AS table_bytes, \
             SUM(CASE WHEN s.type = 'index' THEN d.pgsize ELSE 0 END) AS index_bytes \
             FROM dbstat AS d JOIN sqlite_schema AS s ON d.name = s.name \
             WHERE s.type IN ('table', 'index') AND s.tbl_name IN ({}) GROUP BY s.tbl_name",
            vec!["?"; params.len()].join(", ")
        ),
        params,
    }
}

pub fn table_stats(
    table: &str,
    sample: Option<&Value>,
    physical: Option<&Value>,
    counted_all: bool,
) -> Value {
    let mut answer = json!({"table": table});
    if let Some((rows, sampled, bytes)) = sample.and_then(|sample| {
        Some((
            sample["row_count"].as_u64()?,
            sample["sample_rows"].as_u64()?,
            sample["sample_payload_bytes"].as_u64()?,
        ))
    }) {
        let exact = counted_all || rows < COUNT_LIMIT;
        let payload = bytes.saturating_mul(rows).checked_div(sampled).unwrap_or(0);
        answer["row_count"] = json!(rows);
        answer["row_count_exact"] = json!(exact);
        answer["sample_rows"] = json!(sampled);
        answer["sample_payload_bytes"] = json!(bytes);
        answer["estimated_payload_bytes"] = json!(payload);
        answer["payload_basis"] = json!(if exact {
            "sampled_at_exact_count"
        } else {
            "sampled_at_row_count_floor"
        });
    } else {
        answer["row_count"] = Value::Null;
        answer["estimated_payload_bytes"] = Value::Null;
        answer["payload_basis"] = json!("unavailable");
    }
    if let Some(row) = physical {
        answer["table_bytes"] = json!(row["table_bytes"].as_u64());
        answer["index_bytes"] = json!(row["index_bytes"].as_u64());
    }
    answer
}
