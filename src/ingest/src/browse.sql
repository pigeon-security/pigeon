CREATE INDEX IF NOT EXISTS browse_sighting_sha_id ON index_sightings(sha256,id);

CREATE INDEX IF NOT EXISTS browse_sighting_sha_run ON index_sightings(sha256,run);

CREATE INDEX IF NOT EXISTS browse_hint_reverse ON index_hints(b,a,kind);

CREATE TABLE IF NOT EXISTS browse_nodes (
  id TEXT PRIMARY KEY,
  parent TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  account TEXT NOT NULL,
  bucket TEXT NOT NULL,
  key TEXT,
  member_path TEXT,
  member_chain TEXT,
  logical_bytes INTEGER NOT NULL DEFAULT 0,
  synthetic INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS browse_children ON browse_nodes(parent, name, id);

CREATE INDEX IF NOT EXISTS browse_top_children ON browse_nodes(parent, kind, logical_bytes DESC, id);

CREATE INDEX IF NOT EXISTS browse_top_nodes ON browse_nodes(kind, logical_bytes DESC, id);

CREATE INDEX IF NOT EXISTS browse_account_top_nodes ON browse_nodes(account, kind, logical_bytes DESC, id);

CREATE TABLE IF NOT EXISTS browse_entries (
  id TEXT PRIMARY KEY,
  sighting_id TEXT NOT NULL UNIQUE,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  mime TEXT NOT NULL,
  kind TEXT NOT NULL,
  band INTEGER NOT NULL,
  scopes TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS browse_file_paths ON browse_entries(sha256,sighting_id);

CREATE TABLE IF NOT EXISTS browse_sizes (
  scope TEXT NOT NULL,
  id TEXT NOT NULL,
  size INTEGER NOT NULL,
  PRIMARY KEY (scope, size DESC, id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS browse_unique (
  scope TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  PRIMARY KEY (scope, sha256)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS browse_totals (
  scope TEXT PRIMARY KEY,
  logical_files INTEGER NOT NULL DEFAULT 0,
  logical_bytes INTEGER NOT NULL DEFAULT 0,
  unique_payloads INTEGER NOT NULL DEFAULT 0,
  unique_bytes INTEGER NOT NULL DEFAULT 0,
  child_count INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS browse_facets (
  scope TEXT NOT NULL,
  dimension TEXT NOT NULL,
  name TEXT NOT NULL,
  files INTEGER NOT NULL,
  bytes INTEGER NOT NULL,
  PRIMARY KEY (scope, dimension, name)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS browse_top_facets ON browse_facets(scope, dimension, files DESC, name);

CREATE TABLE IF NOT EXISTS browse_parts (
  part TEXT PRIMARY KEY,
  omitted INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS browse_coverage (
  id INTEGER PRIMARY KEY,
  parts INTEGER NOT NULL,
  omitted INTEGER NOT NULL
);

CREATE TRIGGER IF NOT EXISTS browse_count_part AFTER INSERT ON browse_parts BEGIN
  INSERT INTO browse_coverage VALUES (1, 1, NEW.omitted)
  ON CONFLICT(id) DO UPDATE SET parts = parts + 1, omitted = omitted + NEW.omitted;
END;

CREATE TRIGGER IF NOT EXISTS browse_count_child AFTER INSERT ON browse_nodes BEGIN
  INSERT INTO browse_totals(scope, child_count) VALUES (NEW.parent, 1)
  ON CONFLICT(scope) DO UPDATE SET child_count = child_count + 1;
  UPDATE browse_nodes SET logical_bytes = COALESCE((
    SELECT t.logical_bytes FROM browse_totals t WHERE t.scope = NEW.id
  ), 0) WHERE id = NEW.id;
END;

CREATE TRIGGER IF NOT EXISTS browse_count_entry AFTER INSERT ON browse_entries BEGIN
  INSERT INTO browse_totals(scope, unique_payloads, unique_bytes)
  SELECT a.value, 1, NEW.size FROM json_each(NEW.scopes) a
  WHERE NOT EXISTS (
    SELECT 1 FROM browse_unique u WHERE u.scope = a.value AND u.sha256 = NEW.sha256
  )
  ON CONFLICT(scope) DO UPDATE
  SET unique_payloads = unique_payloads + 1, unique_bytes = unique_bytes + NEW.size;
  INSERT OR IGNORE INTO browse_unique(scope, sha256)
  SELECT value, NEW.sha256 FROM json_each(NEW.scopes);
  INSERT INTO browse_totals(scope, logical_files, logical_bytes)
  SELECT value, 1, NEW.size FROM json_each(NEW.scopes) WHERE TRUE
  ON CONFLICT(scope) DO UPDATE
  SET logical_files = logical_files + 1, logical_bytes = logical_bytes + NEW.size;
  UPDATE browse_nodes SET logical_bytes = logical_bytes + NEW.size
  WHERE id IN (SELECT value FROM json_each(NEW.scopes));
  INSERT INTO browse_sizes(scope, id, size)
  SELECT value, NEW.id, NEW.size FROM json_each(NEW.scopes);
  INSERT INTO browse_facets(scope, dimension, name, files, bytes)
  SELECT value, 'mime', NEW.mime, 1, NEW.size FROM json_each(NEW.scopes) WHERE TRUE
  ON CONFLICT(scope, dimension, name) DO UPDATE SET files = files + 1, bytes = bytes + NEW.size;
  INSERT INTO browse_facets(scope, dimension, name, files, bytes)
  SELECT value, 'kind', NEW.kind, 1, NEW.size FROM json_each(NEW.scopes) WHERE TRUE
  ON CONFLICT(scope, dimension, name) DO UPDATE SET files = files + 1, bytes = bytes + NEW.size;
  INSERT INTO browse_facets(scope, dimension, name, files, bytes)
  SELECT value, 'size', CAST(NEW.band AS TEXT), 1, NEW.size FROM json_each(NEW.scopes) WHERE TRUE
  ON CONFLICT(scope, dimension, name) DO UPDATE SET files = files + 1, bytes = bytes + NEW.size;
END
