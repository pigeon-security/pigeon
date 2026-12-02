-- The apply step drains the old tables in bounded batches before dropping them.
-- Separate names keep a retry or a late 0009 writer away from rebuilt rows and coverage.
DROP TABLE IF EXISTS browse_run_entries;

DROP TABLE IF EXISTS browse_run_parts;

CREATE TABLE IF NOT EXISTS browse_history_parts (
  run TEXT NOT NULL,
  part INTEGER NOT NULL,
  lines INTEGER NOT NULL,
  invalid INTEGER NOT NULL,
  PRIMARY KEY (run, part)
);

-- Intern a run name once rather than repeating it in all three B-trees for every line.
CREATE TABLE IF NOT EXISTS browse_run_names (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);

-- Size and member index use integer storage when they fit in SQLite's signed
-- range, otherwise decimal text. BLOB affinity leaves both types unchanged.
CREATE TABLE IF NOT EXISTS browse_history_entries (
  run INTEGER NOT NULL,
  part INTEGER NOT NULL,
  line INTEGER NOT NULL,
  sighting BLOB NOT NULL,
  sha256 BLOB,
  dry_run INTEGER NOT NULL,
  verdict TEXT NOT NULL,
  reason TEXT NOT NULL,
  size BLOB NOT NULL,
  kind TEXT NOT NULL,
  flags TEXT NOT NULL,
  path_truncated INTEGER NOT NULL,
  archive_disposition TEXT,
  not_opened_reason TEXT,
  not_opened_format TEXT,
  at_ms INTEGER,
  member_index BLOB,
  member_depth INTEGER,
  manifest_offset INTEGER,
  manifest_length INTEGER,
  PRIMARY KEY (run, part, line)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS browse_history_file_hash ON browse_history_entries(sha256, run)
WHERE dry_run=0;

CREATE INDEX IF NOT EXISTS browse_history_file_sighting ON browse_history_entries(sighting, run)
WHERE dry_run=0;
