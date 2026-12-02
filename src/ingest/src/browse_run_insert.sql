WITH candidates AS (
  SELECT value AS row,
         json_extract(value,'$.sighting') AS sighting, json_extract(value,'$.sha256') AS sha
  FROM json_each(?3)
  WHERE NOT EXISTS (SELECT 1 FROM browse_history_parts WHERE run=?1 AND part=?2)
), checked AS (
  SELECT c.*,
         n.id IS NOT NULL AS exact
  FROM candidates c
  LEFT JOIN browse_entries e ON e.sighting_id=c.sighting
  LEFT JOIN browse_nodes n ON n.id=e.id AND n.synthetic=0
    AND json_extract(c.row,'$._index.full_paths')=1
    AND n.account=json_extract(c.row,'$.origin.account')
    AND n.bucket=json_extract(c.row,'$.origin.bucket')
    AND n.key=json_extract(c.row,'$.origin.key')
    AND n.member_path IS json_extract(c.row,'$.member.path')
)
INSERT INTO browse_history_entries (
  run,part,line,sighting,sha256,dry_run,verdict,reason,size,kind,flags,path_truncated,
  archive_disposition,not_opened_reason,not_opened_format,at_ms,member_index,member_depth,
  manifest_offset,manifest_length
)
SELECT (SELECT id FROM browse_run_names WHERE name=?1),?2,json_extract(row,'$.cursor.line'),
       -- Normal digests take 32 bytes. Preserve other legacy spellings verbatim.
       CASE WHEN length(sighting)=64 AND lower(hex(unhex(sighting)))=sighting THEN unhex(sighting) ELSE sighting END,
       CASE WHEN length(sha)=64 AND lower(hex(unhex(sha)))=sha THEN unhex(sha) ELSE sha END,
       json_extract(row,'$.dry_run'), json_extract(row,'$.verdict'), json_extract(row,'$.reason'),
       CASE WHEN typeof(json_extract(row,'$.size'))='integer' THEN json_extract(row,'$.size') ELSE row -> '$.size' END,
       json_extract(row,'$.kind'), json_extract(row,'$.flags'), json_extract(row,'$.path_truncated'),
       json_extract(row,'$.archive_disposition'), json_extract(row,'$.not_opened.reason'), json_extract(row,'$.not_opened.format'),
       json_extract(row,'$.at_ms'),
       CASE WHEN typeof(json_extract(row,'$.member.index'))='integer' THEN json_extract(row,'$.member.index') ELSE row -> '$.member.index' END,
       json_extract(row,'$.member.depth'),
       CASE WHEN NOT exact THEN json_extract(row,'$._index.offset') END,
       CASE WHEN NOT exact THEN json_extract(row,'$._index.length') END
FROM checked WHERE true
ON CONFLICT DO NOTHING
