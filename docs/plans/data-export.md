# Data export: a Data store as plain files in a B2 bucket of its own

Status: built on `claude/` in one landing: the pure module (`src/ingest/src/export.rs`), the
Data Worker's job (`src/data-worker/src/export.rs`), `data.export` on the record, its plan
binding and key slot, and the tools `data_export_start` and `data_export_status`.

The B2 backup ([backblaze-backup.md](backblaze-backup.md)) keeps every object under a
content-addressed key (`backup/v1/<sha256(key)>/<sha256(bytes)>`): complete and verifiable, but
only pigeon can read it. A Data export is a one-off, fully independent copy of the same store
that a person can open with nothing but a B2 client: every distinct file once, under a
readable name and its own type, mail as `.eml`, with an index from every original path to the
file it is now. It reads the store's R2 bucket (falling back to the backup's copy) and its
index database; it changes neither.

## Layout

```
README.txt
INDEX.csv        one row per original path: backup_path, sha256, size, content_type,
INDEX.jsonl        original_account, original_bucket, original_path, member_path,
                   modified, is_primary, state
SHA256SUMS       sha256sum -c reads it
pdf/Report.pdf
pdf/report-aaaaaaaa.pdf     another content with the same name, case folded
jpg/IMG_0001.jpg            .JPEG, .jpeg, .jpe: one folder
docx/…  mov/…  png/…
zip/archive.zip             only a zip that could not be opened completely
no-extension/…              no extension and no known content type
eml/2025-03-14-01234567-89ab-8def-8123-456789abcdef.eml
```

- **One file per content.** Contents are named by their first sighting in
  `(seen_ms, id)` order: a top-level file by its key's last segment, a zip member by its path's
  last segment. Every other sighting of the same bytes is a row of the index pointing at the
  same file (`is_primary: false`): duplicates cost nothing.
- **Type folders.** A file's folder is its own extension, lower case and canonical (`jpeg`,
  `jpe`, `jfif` → `jpg`; `tif` → `tiff`; `htm` → `html`; `yml` → `yaml`; `mpeg` → `mpg`;
  `markdown` → `md`), since a sniff often says only `application/octet-stream`. A name with no
  extension gets one from its sniffed type when that type has exactly one (`ext_added`); else
  it goes to `no-extension/`. Each object carries its `Content-Type` and a
  `Content-Disposition` with its name, so a browser download keeps it.
- **Safe names.** `/`, `\` and control characters become `_`; names are trimmed; `.`, `..` and
  empty become `unnamed`; a name longer than 180 bytes loses the end of its stem, never its
  extension. Changed names count as `renamed`.
- **Collisions.** Two contents never share a path, compared case folded (the copy will land on
  case-insensitive disks). The later one takes `-<first 8 hex digits of its SHA-256>` before
  its extension, then `-<16 digits>`, then its whole SHA-256. A suffix from the content (not
  `-2`, `-3`) keeps every name the same however the naming pages fall, and across rounds.
- **Zips are unpacked.** A zip whose members the index holds, and none of whose lines carry a
  flag saying it was opened only partly (`encrypted`, `unsafe_path`, `bomb_suspect`,
  `too_many_entries`, `member_too_large`, `depth_limit`, `crc_mismatch`, `unreadable`, …), is
  not written: its members are files of their own, and its index rows show `unpacked`. A zip
  opened partly is written whole under `zip/`, so nothing is lost. Document bundles (`docx`,
  `xlsx`, `pptx`, `odt`, `epub`, `jar`, …) are files, never unpacked: only the `zip` folder is.
- **Mail** is `eml/YYYY-MM-DD-<uuid>.eml`: received mail (`items`, `message/rfc822`) and
  `.eml` files alike. The date is the `Date:` header's calendar date as written, else the first
  sighting's time, else when it was seen. The UUID is a version 8 UUID (RFC 9562) from the
  message's SHA-256, so the same message always has the same name. A received message's index
  row has account `mail` and its `Message-ID` as `original_path`.
- **Objects** are private (`x-amz-acl: private`), encrypted (`AES256`), carry
  `x-amz-meta-sha256` and, when it is plain ASCII, the source's time as `x-amz-meta-modified`.
  Every put sends `Content-MD5` (Object Lock requires it), and each object is read back
  (`HEAD`: size, SHA-256, retention) before it counts as copied.

## The bucket

A new B2 bucket, not the backup's, with:

- **Object Lock on, default retention Governance, 30 days.** Governance, not Compliance, so the
  bucket's owner can lift it with a `bypassGovernance` key if ever needed; pigeon's key cannot.
- **Private**, no lifecycle rule that deletes.
- **A restricted key** for that bucket only, with exactly the backup key's rights
  (`listBuckets`, `listFiles`, `readBuckets`, `readFiles`, `writeFiles`,
  `readBucketRetentions`, `readFileRetentions`): no delete, no bypass, no retention change.

The Data Worker checks all three before every copy page and stops on any failure
(`Target::verified_export`).

## The record, the binding, the key

```json
"data": {
  "backup": {"bucket": "example-backup-bucket", …},
  "export": {"bucket": "example-export-bucket",
             "endpoint": "https://s3.<region>.backblazeb2.com", "region": "<region>",
             "mode": "dry_run", "round": 0}
}
```

- `data.export` needs `data.backup` (the export runs on its queue), a bucket other than the
  backup's, the endpoint of its region, the instance's Jobs audit bucket (its report's home),
  the store in a Worker of its own, and a linked account. The home instance's store is not
  exported this way. A shared account tenant's record claims its export key's slot beside its
  backup's (`tenancy::tenant_export_slot`), and `tenancy::permit_step` binds an export only on
  its own Data Worker with that slot; the incumbent of a shared account is not offered one yet.
- Its **generation** is 16 hex digits of SHA-256 over `export-v1`, the bucket, the endpoint,
  the mode and `round`. A new mode or round is a new run; the same is the same run.
- The plan's `UploadDataWorker` step carries the binding, and the module digest covers it, so
  approving the plan with the passkey is what approves the export: no policy change. The Worker
  is uploaded with `EXPORT` (the binding's JSON) and `EXPORT_B2_KEYS` (the Secrets Store
  secret `DATA_B2X_<STORE>`, or `<STORE>_B2_EXPORT_KEY` for a store with its own name).
  `instance_apply` refuses an upload whose record no longer gives the approved binding.
- The key is stored by the console write `data-export-key-set` ("Check and store the Data
  export's B2 key"), which checks the key against the bucket exactly as `data-backup-key-set`
  does, then saves it with the passkey.

## The job

`data_export_start` queues the first step on the store's backup queue, as
`Message::Export {generation, export, step}`. The Data Worker drops any message whose backup
generation or export generation is not the one it binds. Each delivery does one bounded step
and queues the next:

1. **Name** (`Step::Name`): pages of 80 stored blobs in `(first_seen_ms, sha256)` order, then
   the received messages by item id. Each page reads its blobs' sightings, names them, checks
   the paths it may take against those stored (`export_objects.path_key` is unique) and inserts
   them. Naming is sequential, so the order and every name are deterministic; a page delivered
   twice inserts nothing new. A dry run ends here and writes its report.
2. **Copy** (`Step::Copy`), in **8 lanes side by side**. The first copy step (with no lane)
   fans out: it makes each lane's cursor in D1 (`export_lanes`, migration
   `0016_export_lanes`) after its `after_seq` and queues each lane's first page; delivered
   again, it finds them made and queues nothing. Lane `n` copies the rows with
   `seq % 8 == n`, a page at a time (up to 48 rows, or 64 MiB of small objects). A page is
   fixed by `seq` and size, never by state, so the same message always reads the same page;
   once its rows are copied it moves the lane's cursor by compare-and-swap and queues the next
   page, and a copy of the message that finds the cursor elsewhere queues nothing: a lane
   never forks. A lane with nothing left is done; the last one done claims the index in one
   statement, so it is queued once. The Data Worker runs up to 4 export steps of one queue
   batch at once.

   A row already in B2, verified, is marked copied; else its bytes are read from R2 (or the
   backup's copy, if R2 no longer has them), their SHA-256 checked, put and verified. A file
   over 16 MiB becomes its own **Large** step: a multipart upload of 16 MiB parts, 4 parts per
   delivery, the SHA-256 state carried in the message, completed then verified, aborted on
   failure. B2 being unavailable retries the delivery (on the last one, the page's rows stay
   `named` and the lane goes on); anything else marks the row `failed` with its reason, or
   `missing` when neither R2 nor the backup has it. A reason is the failure's category, then
   B2's HTTP status and error code when it gave them (`b2_refused:403:AccessDenied`); a put B2
   accepted whose object a `HEAD` then does not find is `b2_absent_after_put`. A new run (round or restart) resets the
   lanes, and a large copy left queued is copied again.
3. **Index** (`Step::Index`): waits (5 minutes at a time, at most a day) for large copies to
   finish, then writes `INDEX.csv`, `INDEX.jsonl` and `SHA256SUMS` in parts of at least
   6 MiB.
4. **Finish**: a run writes `README.txt`; both modes write the report.

The job writes `progress.json` and `report.json` under
`audit/v1/instances/<instance>/export/<generation>/` in the Jobs audit bucket. The report
holds counts only, never a name: objects and bytes, by origin (`file`, `member`, `zip_whole`,
`mail`, `unpacked`), by state, the 60 largest folders, renamed, extensions added, index rows
and failures by reason.

The naming lives in the store's own D1 (`export_objects`, `export_parents`, migration
`0015_export`). A new round keeps every name and copies again only what is not yet verified in
B2.

## Tools

- `data_export_start {instance, restart?}`: refused without an approved `data.export`, and
  while the same generation was started and has not finished. With `restart: true`, a run that
  has not moved for a day starts again (naming and copies resume; nothing is copied twice).
- `data_export_status {instance}`: the approved bucket, mode and generation, the key slot, the
  run's phase and pages, the report, and notes on what to do next.

## Runbook

1. Create the export bucket in B2: private, Object Lock on, default retention **Governance,
   30 days**. Create a key restricted to it with the backup key's rights.
2. `instance_propose` `data.export {bucket, endpoint, region, mode: "dry_run"}`; approve it
   with the passkey.
3. Store the key: console write `data-export-key-set`, with the passkey.
4. `instance_plan`, then `instance_apply`, with the passkey: the Data Worker is uploaded with
   the export bound.
5. `data_export_start`; follow `data_export_status` until `finished`. Read the dry run's
   report: objects, folders, renamed, missing.
6. `instance_propose` `data.export.mode: "run"`; approve; plan and apply; `data_export_start`.
7. When the report shows every object copied, check a sample by hand and run
   `sha256sum -c SHA256SUMS` over a download. Failed or missing rows: fix the cause, then
   `data.export.round + 1`, plan, apply, start.
8. Remove `data.export` from the record when done; plan and apply unbind it. The bucket and its
   key stay with their owner.
