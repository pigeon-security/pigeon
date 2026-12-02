WITH page AS (
  SELECT *, CASE typeof(sighting) WHEN 'blob' THEN lower(hex(sighting)) ELSE sighting END AS sighting_text
  FROM browse_history_entries WHERE run=(SELECT id FROM browse_run_names WHERE name=?1)
    AND part=?2 AND line>=?3 ORDER BY line LIMIT ?4
)
SELECT h.line,
       CASE WHEN h.manifest_offset IS NULL AND n.id IS NOT NULL THEN json_object(
         'cursor', json_object('part',h.part,'line',h.line),
         'sighting', h.sighting_text,
         'verdict', h.verdict,
         'reason', h.reason,
         'dry_run', json(CASE h.dry_run WHEN 0 THEN 'false' ELSE 'true' END),
         'origin', json_object('account',n.account,'bucket',n.bucket,'key',n.key),
         'member', json(CASE WHEN h.member_depth IS NOT NULL THEN json_object(
           'path',n.member_path,'index',json(CAST(h.member_index AS TEXT)),'depth',h.member_depth
         ) END),
         'path_truncated', json(CASE h.path_truncated WHEN 0 THEN 'false' ELSE 'true' END),
         'sha256', CASE typeof(h.sha256) WHEN 'blob' THEN lower(hex(h.sha256)) ELSE h.sha256 END,
         'size', json(CAST(h.size AS TEXT)),
         'kind', h.kind,
         'flags', json(h.flags),
         'archive_disposition', h.archive_disposition,
         'not_opened', json(CASE WHEN h.not_opened_reason IS NOT NULL THEN json_object(
           'reason',h.not_opened_reason,'format',h.not_opened_format
         ) END),
         'at_ms', h.at_ms
       ) END AS entry,
       h.manifest_offset, h.manifest_length
FROM page h
LEFT JOIN browse_entries e ON h.manifest_offset IS NULL AND e.sighting_id=h.sighting_text
LEFT JOIN browse_nodes n ON n.id=e.id AND n.synthetic=0
ORDER BY h.line
