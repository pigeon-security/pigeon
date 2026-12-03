# Deleting archive blobs a run proved redundant

Status: **built on `claude/data-delete-extracted-archives`, latent until the Data Worker plan is
applied** (2026-12-01). Related: [data-browse.md](data-browse.md),
[ingest-archives.md](ingest-archives.md), [ingest.md](ingest.md) decision 13.2.

## Why

Some very large zips (tens of GB, such as Takeout exports) were stored whole as blobs in an instance's
Data bucket. A run with `keep_archives: false` that re-opens them proves each one redundant:
every member is stored on its own, and the originals stay in the source bucket. Deleting such
a blob in R2 by hand would leave the D1 index and catalog claiming it is stored. This plan adds
a reviewed, owner-approved deletion that keeps them consistent.

## Calls

| Tool | Example arguments | Result |
| --- | --- | --- |
| `data_archive_delete_plan` | `{"instance":"home-a","run":"<run-id>","limit":10}` | Read-only review of one page of the run's candidates: each eligible blob with its evidence and `evidence_digest`, each refused one with a `reason`; `next_cursor`. When any is eligible, a pending approval of exactly those blobs (kind `data_archive_delete`) for the instance owner. |
| `data_archive_delete_plan` | `{"instance":"home-a","run":"<run-id>","sha256s":["<64 hex>"]}` | The same, for named blobs (at most 25). |
| `data_archive_delete_plan` | `{"instance":"home-a","run":"<run-id>","rebuild_evidence":true,"part":0}` | Rebuilds the run's evidence projection from its manifest, two parts a call (`next_part`). Derived rows only; asks nothing. |
| `data_archive_delete_apply` | `{"plan":"<approval id>"}` | Runs on approval (the platform calls it once, as the planner). Deletes the approved blobs; calling again resumes or answers `already_deleted`. |

Both tools belong to the `data-ingest` capability, need an approved standalone Data Worker
(not inline), and refuse anyone but the person with an explicit **owner** role on the instance
(an operator grant or platform admin is not enough). Core signs each request with the
instance's `DATA_KEY` at `POST /data/archive-delete`; the Worker checks the signature and the
instance binding. Pages are at most 25 blobs; nested archives, sightings and parts read per
blob are bounded. Answers and logs carry hashes, counts and reasons, never a path or a name.

## The evidence rule

A blob `X` is eligible for run `R` when all of these hold (`pigeon_ingest::archive_delete`):

1. **The run.** `job.json` is this instance's, live (`dry_run` false) and `keep_archives`
   false; `status.json` and `report.json` say `done` (not failed, stopped, or budget spent);
   `checkpoint.json` names `seq` parts and stopped inside nothing; the projection holds every
   part below `seq` and no line of them failed to parse.
2. **The blob.** `index_blobs` holds `X` with kind `archive`, mime `application/zip` and key
   `blobs/sha256/aa/bb/X`; no deletion of `X` is under way.
3. **Extracted completely.** Every line of `X` in `R` is `not_kept` or a twin. The `not_kept`
   lines have reason `extracted` or `seen_in_run`. At least one must be `extracted`, with no
   flags except `unsafe_path`/`symlink`, and carry the **`extracted` marker** with `members > 0`.
   A twin is an `unchanged` or `duplicate` line of the same bytes, with reason `same_source`,
   `in_r2` or `seen_in_run` and no flags except `unsafe_path`/`symlink`. A twin accounts for
   its source location but does not prove extraction. An earlier run's line that stored the
   zip whole (often partly extracted and flagged `bomb_suspect`) proves nothing either.
4. **Every member held.** The projection holds exactly `members` distinct direct member
   sightings of `X` in `R`, their sizes adding up to `member_bytes`; none is lost (verdict
   other than `upload`/`duplicate`/`unchanged`/`not_kept`, empty hash, or a flag `encrypted`,
   `crc_mismatch`, `member_too_large`, `too_large`, `transformed`); every held member's blob is
   still in `index_blobs`; every `not_kept` member passes rules 3–4 itself (at most 8 levels,
   64 nested archives). A member that is a zip kept whole (`not_opened`, `bomb_suspect`,
   `depth_limit`, `unreadable`) counts as held: its bytes are stored.
5. **Nothing else keeps it.** Every `index_sightings` row of `X` matches one of `R`'s own
   `not_kept` or twin lines (same sighting id: same source location). A sighting at another
   path or in another archive that `R` did not account for refuses it (`referenced_elsewhere`);
   so does an `items` record row (`referenced_by_record`) or a transform link from it
   (`transform_linked`).

The evidence (run, blob, size, key, BLAKE3, parts, the covered sighting ids, members,
member_bytes, reopened, nested archives) is hashed into `evidence_digest`. Refusal reasons: `run_not_found`, `dry_run`,
`keeps_archives`, `not_finished`, `not_succeeded`, `no_checkpoint`, `no_manifest`,
`evidence_incomplete`, `not_stored`, `already_deleted`, `deletion_in_progress`, `not_archive`,
`not_extracted_in_run`, `kept_in_run`, `archive_flagged`, `conflicting_decisions`,
`no_extraction_marker`, `extraction_incomplete`, `members_missing`, `member_not_held`,
`member_blob_missing`, `nested_unproven`, `too_many_nested`, `too_deep`, `too_many_sightings`,
`referenced_elsewhere`, `referenced_by_record`, `transform_linked`; at apply also
`evidence_changed`, `object_mismatch`, `changed`.

### The manifest field (from `claude/ingest-reopen-large-archives`)

The rule relies on the ingest branch's field (commit `ab24e1e`, docs/plans/ingest.md 13.2),
which this branch is rebased on and does not redefine: `ManifestLine.extracted`, present only
on a line with verdict `not_kept` and reason `extracted`, `{"members": N, "member_bytes": B,
"reopened": true}` (`reopened` omitted when false). The run writes it only when no flag stopped
the walk and all N direct member lines (same object, `member.parent_sha256` = the zip's hash,
`member.chain` one longer) are held, their sizes adding up to B. The reviewer does not take the
marker on trust: it recounts the projected member lines and their bytes against it. `reopened`
is recorded in the evidence but not required (a `not_kept` copy of a zip stored whole elsewhere
is proven the same way).

## The projection

The catalog D1 contains the evidence projection:

- `archive_delete_parts`: manifest line counts, invalid lines, and discovery and member
  coverage per part.
- `archive_delete_archives (run, sighting, sha256, depth, verdict, reason, kind, flags, members,
  member_bytes, reopened, part, line)`: every archive line of the run.
- `archive_delete_members (run, parent_sha256, sighting, sha256, class, size, part, line)`: direct
  members of archives selected for evidence, including required nested chains.

The main D1 holds the durable deletion state alongside the index:

- `archive_deletions (sha256, approval, run, r2_key, size, evidence, state, started_ms,
  finished_ms)`: the tombstones; `archive_delete_jobs` (each approval's list) and
  `archive_delete_audit` (one line per step).

The Data Worker writes them after indexing each part of a live run that does not keep
archives, from the queue or the managed destination. Rows are keyed by sighting, so a part
applied twice, out of order, or repeated by a run that resumed inside an object keeps one row
per sighting, its latest line. A live part projects member evidence for archives already
discovered or marked in that part. Rebuild a completed run when a marker appears after
its members or when it was indexed before the migration. The rebuild discovers archives
first, then projects member rows. Pass the returned `next_part` back as `part` until it
is null.

## Approval and apply

- The plan's approval payload is `{instance, run, items: [{sha256, size, evidence_digest}]}`,
  sorted by hash; its digest (`payload_digest`, kind `data_archive_delete`, subject the
  instance) is what the owner signs with their passkey. The approver is the owner; it waits a
  day. The Approvals tab shows counts, sizes, short hashes and member counts only.
- On approval the platform runs `data_archive_delete_apply {plan}` on the instance. Core
  checks the owner role and the payload digest, re-reviews the exact list and requires each
  evidence digest unchanged before it spends the approval (`approval.take`). It then has the
  Worker apply, and records a policy audit line with counts.
- The Worker records the approval's list once (another list under the same approval is
  refused), then for each blob: judges it again and requires the approved digest and size;
  checks the R2 object's size and `sha256` metadata; then in **one D1 transaction** inserts the
  tombstone (`deleting`) only if the index still holds the blob, every sighting is in the
  approved evidence, and no record row or transform link names it; removes the `index_blobs`
  row under that tombstone and writes the audit line; then deletes the R2 object; then closes the tombstone
  (`deleted`) with an audit line.
- **Consistency.** The index row goes before the object, never after, so no row ever points at
  a missing blob. Every indexed part from then on ends with a fence that removes an
  `index_blobs` row of a blob being deleted, or one recorded from a line older than its
  deletion: a run that saw the object in the window cannot re-index it. A blob the evidence no
  longer supports is left as it is. An interrupted apply resumes from the tombstone on the
  next call (the approval, once spent, lets its own caller resume); a finished one answers
  `already_deleted`. Sightings and catalog rows stay: they record where the file was seen,
  not that its bytes are stored. With the `index_blobs` row gone, the old stored sighting can
  no longer make a later run record the key `unchanged` (that check, and `sightings-many`'s
  `kept_whole`, join `index_blobs`), so a later run reads the source object again rather than
  trust a missing blob.

## Rollout

1. Land the code and inspect the instance plan for the catalog database, its migrations,
   and the Worker upload. The owner approves the cutover with their passkey while ingest
   is quiesced.
2. Verify the Worker uses the new catalog, reconcile any pending deletes, and confirm
   retained manifests cover the projection. The owner separately approves cleanup of
   the legacy derived tables after reviewing the table list. Verify writable headroom.
3. Run `rebuild_evidence` from part 0 until `next_part` is null. A catalog capacity
   pause preserves rebuild progress. The evidence still checks the recorded member
   counts and bytes against the projected member rows.
4. Review with `data_archive_delete_plan`, page by page. Actual archive deletion
   requires its own owner approval.

### Two-location Takeout run

For home-a, one live run must account for **both** source locations of each of the
seven ZIP blobs. Use the 14 full object keys from the owner's saved manifest, not seven
basenames, a guessed prefix or two separate runs. For example, given the old run's top-level
manifest lines in `kept.jsonl` and the seven reviewed SHA-256 strings in `hashes.json`,
prepare the private argument list locally:

```sh
jq -sc --slurpfile wanted hashes.json '
  [.[] | select(.member == null and (.sha256 as $h | $wanted[0] | index($h) != null))]
  | group_by(.sha256) | map(map(.origin.key) | unique)
  | if length == 7 and all(.[]; length == 2) and (flatten | unique | length) == 14
    then flatten else error("expected seven hashes, each at two distinct source keys") end
' kept.jsonl > keys.json
```

Inspect the 14 entries against the two source locations. The following builds the arguments
for the **owner's** `data_ingest_plan` call, without calling any tool. Supply `cap` as the
owner's reviewed live byte ceiling (in bytes, for all 14 objects). Adjust scratch and archive
limits to the largest ZIP and member; a 32 GiB volume cannot walk a 50 GB ZIP.

```sh
jq -n --slurpfile k keys.json --argjson cap "$cap" '{
  instance:"home-a", connection:"do-example-import", keys:$k[0],
  dry_run:false, keep_archives:false, reopen_kept_archives:"all",
  scratch:"volume", scratch_gib:256, archive_inflated_gib:96, archive_member_gib:64,
  max_live_bytes:$cap
}'
```

Check that the plan says 14 keys, none missing, the expected measured bytes and multipart
available. Inspect the cost, deadline and archive limits before approving. On completion,
review the **new** run with `data_archive_delete_plan`. Each eligible hash needs both sighting
IDs covered and a complete extraction marker; the second location may say `not_kept` /
`seen_in_run`. A failed extraction or an unaccounted-for sighting is not evidence. The ingest
itself deletes nothing; actual deletion needs a separate owner approval.

## Risks and open questions

- A later run over the same source with `keep_archives: true` stores the zips again (the
  index no longer holds them). Keep `keep_archives: false` for that prefix.
- The B2 backup is not touched (deletes are never mirrored), and the source copy stays.
- `index_hints` rows where the blob is a transform *output* (`b`) are not checked (no index on
  `b`); archives are never transform outputs today.
- A managed-destination part whose projection failed shows as `evidence_incomplete` until
  `rebuild_evidence` runs.
