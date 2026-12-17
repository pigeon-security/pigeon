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
  (a one-byte `GET`: size, SHA-256, retention) before it counts as copied.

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

- `data.export` needs a bucket other than the backup's (when there is one), the endpoint of
  its region, the instance's Jobs audit bucket (its report's home,
  `data_store::export_audit_bucket`), the store in a Worker of its own, and a linked account.
  It does not need `data.backup`: the export runs on the store's backup queue, which the plan
  creates (with its dead-letter queue and the store's Worker as consumer) for an export even
  without a backup; the bucket notification, inventory and B2 backup key stay the backup's.
  Removing `data.backup` from a record with an export stops new copies to the old backup
  bucket (the store's bucket notification is left in place, and the Worker acknowledges and
  ignores it with no `BACKUP` bound) while the export keeps working. The home instance's store
  is not exported this way. A shared account tenant's record claims its export key's slot, and
  its backup queues, with or without a backup (`tenancy::tenant_export_slot`,
  `tenancy::tenant_backup_queues`), and `tenancy::permit_step` binds an export only on
  its own Data Worker with that slot. The incumbent of a shared account reserves the same
  slot and queues at its re-review (`tenancy::incumbent_export_slot`,
  `tenancy::incumbent_resources`), and its `UploadDataWorker` binds only its record's export,
  on its own Data Worker, with its backup queues, that slot and its Jobs audit bucket
  reserved; before the re-review the plan is refused. Its key is saved with
  `data-export-key-set` like a tenant's.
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
`Message::Export {generation, export, step}`. The Data Worker drops any message whose queue
generation (`BACKUP_GENERATION`, `data_plan::queue_generation_at`: the backup's inventory
generation when there is a backup, else one of the export's own) or export generation is not
the one it binds. Each delivery does one bounded step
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
   `seq % lanes == n`, a page at a time (up to 48 rows, or 64 MiB of small objects). A page is
   fixed by `seq` and size, never by state, so the same message always reads the same page;
   once its rows are copied it moves the lane's cursor by compare-and-swap and queues the next
   page, and a copy of the message that finds the cursor elsewhere queues nothing: a lane
   never forks. A lane with nothing left is done; the last one done claims the index in one
   statement, so it is queued once. The Data Worker runs up to 2 export steps of one queue
   batch at once. Lanes went from 8 to 4 (to spare B2's rate limits, while the refusals
   [below](#when-s3-refuses-a-file) were still unexplained), to 16 once those proved to be
   signatures, and back to 8 after 16 lost five lanes to the dead-letter queue in a day (their
   pages failing five times in a row, most likely the store's database overloaded by sixteen
   lanes' writes). A run keeps the lane count it was made with: each page reads it from its
   cursors (`export::RUN_LANES`), so a change deployed mid-run applies from the next run.

   A lane whose step goes to the dead-letter queue stops, and the run with it: the index is
   claimed only once every lane is done. Every page writes progress, so a copy with no progress
   for two hours (`export::STALLED_MS`) has no lane running. `data_export_status` then reads the
   open lanes (`export::OPEN_LANES`: lane and cursor, never a file) and says so, and
   `data_export_start {resume: true}` queues each open lane again at its cursor
   (`export::resume_steps`). A page is fixed by its cursor and moves its lane by
   compare-and-swap, so a resumed lane copies nothing twice.

   A row already in B2, verified, is marked copied; else its bytes are read from R2 (or the
   backup's copy, if R2 no longer has them), their SHA-256 checked, put and verified. A file
   over 16 MiB becomes its own **Large** step: a multipart upload of 16 MiB parts, 4 parts per
   delivery, the SHA-256 state carried in the message, completed then verified, aborted on
   failure. B2 being unavailable (408, 429, 5xx, or a 400 whose code is `IncompleteBody` or
   `RequestTimeout`) retries the delivery (on the last one, the page's rows stay `named` and
   the lane goes on); a failed export step's retry waits 30 s per delivery so far, at most
   5 minutes (`export::retry_delay_seconds`). Anything else marks the row `failed` with its
   reason, or `missing` when neither R2 nor the backup has it ([failure keys](#failure-keys)).
   A file the S3 path refuses with a 403, or with a 400 `InvalidRequest` at a check, is copied
   again through B2's native API ([below](#when-s3-refuses-a-file)). A new run (round or restart) resets the lanes, and a
   large copy left queued is copied again.
3. **Index** (`Step::Index`): waits (5 minutes at a time, at most a day) for large copies to
   finish, showing `waiting` with the count still running at each check, then writes `INDEX.csv`, `INDEX.jsonl` and `SHA256SUMS` in parts of at least
   6 MiB.
4. **Finish**: a run writes `README.txt`; both modes write the report.

### Retry, without a new round

A new round names every file again before it copies, which on a store of a million files
takes most of a day, though every name is kept. `data_export_start {retry: true}` skips that
for a finished run: no record change, no re-review and no plan. It is refused unless the
current generation is a run whose progress is `finished`, while a copy lane is still open (a
retry already queued), while the record still receives or imports mail, and while the store
holds more blobs (`export::COUNT_BLOBS`) than the last report's rows not from mail
(`export::named_blobs`): those need `data.export.round + 1`. It is a count, not a join of every
blob against its row, which is more than D1 lets one query use.

It starts the lanes afresh with one, `export::RETRY_LANE` (`export::RETRY_START`: failure
samples cleared, a large copy left `queued` counted as still to copy), and queues
`Step::Retry`. Each retry page reads only the rows still to copy, `named`, `failed` or
`missing` (`export::SELECT_RETRY`, through `export_objects_state`, so the copied rows are
never read), copies them as a lane page does and moves the lane by compare-and-swap. The lane
done, the index is claimed, written again and the run finishes again with a new report.
Progress shows `retrying` (its pages) until the index starts.

### Stalls, and B2 being busy

A copy, a retry and an index wait (`export::RESUMABLE`) write progress at every step, so two
hours without any (`export::STALLED_MS`) means nothing of them is queued: most likely a step
in the dead-letter queue. `data_export_status` says so, and `data_export_start {resume: true}`
picks it up where it stands (`export::resume_plan`): a copy's open lanes at their cursors, a
retry's lane at its cursor or (its lane done) the index, and an index wait the index again.

A large copy that B2 still refuses as unavailable on a delivery's last attempt keeps its upload
and waits `export::DEFER_SECONDS` (15 minutes) before going on where it stood, at most
`export::LARGE_DEFERRALS` times (two hours); only then is it aborted and marked failed, for a
retry.

### At most four large copies at once

Large copies run on their own deliveries, beside the pages, so a pass with many of them (a
retry of the videos B2 refused) started them all at once, and B2 refused more of them, and of
the small copies beside them, with `503 SlowDown` and `429`. A page now starts a large copy
only while fewer than `export::LARGE_CONCURRENCY` (4) are queued, across every lane: it takes
its rows up to the large one that would pass the cap (`export::large_cap`) and, with none
free, waits `export::LARGE_CAP_WAIT_SECONDS` (a minute) and tries the same page again. With no
slot free it tends the running ones first ([below](#quiet-large-copies)), so a lost copy never
holds its slot. A copy already queued is not wanted again, so a page delivered again cuts at
the same row.

### Quiet large copies

A large copy is a chain of its own messages, and one that is lost (acknowledged with nothing
queued after it) never reaches the dead-letter queue. So each is tracked in `export_large`
(migration `0018_export_large`): its `chain`, how often it was queued again, when a delivery
last moved it, its waits for B2 and its parts up. The copy pass starts a chain
(`export::START_LARGE`) and each delivery marks it moved on its chain
(`export::TOUCH_LARGE`); a delivery whose chain is no longer the row's was queued again since,
so it gives up its upload and stops. Two chains never copy one file.

At each check the index wait reads the copies still queued (`export::SELECT_QUEUED`) and judges
each (`export::large_verdict`): moved within `export::LARGE_IDLE_MS` (45 minutes, three times
the longest a live one rests), it waits on; quiet, it is queued again from its first part on a
new chain (`export::REQUEUE_LARGE`), at most `export::LARGE_REQUEUES` (2) times; quiet after
that, it is marked `failed` (`lost`) and the index goes on, for a retry. A copy queued before
chains has no row and counts as quiet. The day's wait (`export::WAIT_MAX`) stays as a last
bound.

`data_export_status` lists the large copies running while the run copies, retries or waits (`large_uploads`): sequence
number, type folder, bytes, parts and parts up, waits for B2, times queued again and minutes
quiet, never a path. `data_export_start {requeue: true}` queues again, now, each one quiet for
`export::REQUEUE_IDLE_MS` (20 minutes, longer than a live one rests), while the run copies,
retries or waits.

The job writes `progress.json` and `report.json` under
`audit/v1/instances/<instance>/export/<generation>/` in the Jobs audit bucket. The report
holds counts only, never a name: objects and bytes, by origin (`file`, `member`, `zip_whole`,
`mail`, `unpacked`), by state, the 60 largest folders, renamed, extensions added, index rows
and failures by reason.

The naming lives in the store's own D1 (`export_objects`, `export_parents`, migration
`0015_export`). A new round keeps every name and copies again only what is not yet verified in
B2.

### The check, by a one-byte range

Before a put and after it, the copy checks the object with `GET` and `Range: bytes=0-0`
(`Target::export_exists`), not `HEAD`: a `HEAD` answer has no body, so a refusal of one carries
no error code, while a `GET`'s carries B2's `<Code>`. 404 is "not there". A 206 gives the size
as the `Content-Range` total (`bytes 0-0/<total>`), a 200 (an answer in whole) its
`Content-Length`; an empty object has no first byte, so a 416 is read again without the range,
which returns nothing. The size and `x-amz-meta-sha256` must match (else `existing_differs`),
then `GET ?retention` must show an active lock (else `no_retention`). The backup keeps its
`HEAD` (`Target::exists`): its keys are hex only.

### When S3 refuses a file

About a third of one store's files were refused every time with a code-less 403 from the
`HEAD`, while the same key copied the rest: the likeliest cause is a file name (spaces,
punctuation, non-ASCII, decomposed accents) whose SigV4 canonical path B2 computes
differently. So a file the S3 path refuses with **a 403, with any code or none, at the check,
the put or the check after it** (or a put the check after it does not find) is copied again
through **B2's native API** with the same key (its S3 access key ID is the B2 key ID, its
secret the application key; `src/data-worker/src/export/native.rs`).

Round 3 showed the names were not it: with the check a ranged `GET`, B2 answered 25,037 files
of every kind of name (15,813 of them `plain`) with **400 `InvalidRequest`** at the check
before the put, and 22 at the check after it. So a 400 with a code in
`native::CHECK_FALLBACK_CODES` (`InvalidRequest`) **at the check or the verify** falls back
too (`native::falls_back(stage, reason)`); a put B2 calls invalid does not. Nothing else falls
back: unavailable retries the delivery as before, and any other failure stays the S3 path's.

- One authorization (`b2_authorize_account`) per copy page or large-copy delivery, opened on
  its first refused file, and one upload URL for the page; a refused authorization fails the
  page's later fallbacks with its reason rather than ask again. The bucket's ID is the key's
  own `allowed.buckets` entry, else `b2_list_buckets` by name.
- **Check**: `b2_list_file_names` from the path, one file, exact name; then
  `b2_get_file_info` when the list does not carry the retention.
- **A file of at most 16 MiB**: `b2_get_upload_url`, then one upload with `X-Bz-File-Name` (the
  path's UTF-8 bytes percent-encoded but `A-Z a-z 0-9 - . _ ~ /`), its `Content-Type`,
  `X-Bz-Content-Sha1`, `X-Bz-Server-Side-Encryption: AES256`, and as file info `sha256` (an S3
  read shows `x-amz-meta-sha256`), `b2-content-disposition` (the S3 put's value) and `modified`
  when the S3 put sends it, each value percent-encoded the same way.
- **A larger file**: its Large step restarts from part 1 natively, on the next delivery (any
  S3 upload aborted): `b2_start_large_file` (the same type, info and encryption),
  `b2_get_upload_part_url`, `b2_upload_part` with each part's SHA-1 (16 MiB parts, 4 per
  delivery), `b2_finish_large_file` with `partSha1Array`. The message carries `native`,
  `file_id` and `part_sha1s`, absent from S3 copies so older messages still parse; a failure
  cancels the unfinished file (`b2_cancel_large_file`).
- **Retention**: no retention header is sent (the key has no `writeFileRetentions`), so
  Object Lock's bucket default, Governance 30 days, applies as to an S3 put.
- **Verified** like the S3 path: the file found by the check above must have the size, the
  `sha256` info and an active `fileRetention` (mode `governance`, `retainUntilTimestamp` in the
  future; the key has `readFileRetentions`). Only a verified file counts as copied.
- Native errors are JSON `{status, code, message}`: the reason keeps the status and the
  cleaned `code`, never the `message` (it can name the file). 408, 429, 5xx and
  `service_unavailable` are `b2_unavailable`. The message goes to the failure's detail, as an
  S3 `<Message>` does ([samples](#failure-samples)).

### Failure keys

A failed row's reason is `stage:via:category[:status][:code]|traits`
(`export::failure_key`), naming no file:

- **stage**: `check` (before the put), `put` (the single put, or a multipart start),
  `part`, `complete`, `verify` (the check after it).
- **via**: `s3`, or `native` when the fallback failed too (its failure is the one kept).
- **category**, **status**, **code**: the failure's category (`b2_refused`, `b2_unavailable`,
  `existing_differs`, `no_retention`, `checksum_mismatch`, `unsupported`, …), then B2's HTTP
  status and error code when it gave them. A put whose check after it finds nothing is
  `b2_refused:absent_after_put`.
- **traits**: what kind of name the path's last segment is (`export::name_traits`): `space`,
  `punct` (any of `!'()*+,;=&@$[]#%`), `non_ascii`, `decomposed` (a combining mark, not NFC),
  `long` (over 150 bytes), joined with `+` in that order, or `plain`.

For example `check:s3:b2_refused:403:SignatureDoesNotMatch|space+punct`, or
`put:native:b2_refused:403:unauthorized|non_ascii+decomposed`. The report counts failures by
this key.

### Failure samples

A key says where and with what code B2 refused, not why. A failure's detail (the Worker's log
line) carries B2's own message after the status, the S3 `<Message>`
(`backup_upload::error_message`) or the native `message` (`native::native_message`), and,
for the check of an existing object, which of its two requests was refused (`object GET` or
`retention GET`). When a row fails, its detail is redacted (`export::redact_detail`: the
path, percent-encoded or not, each segment of three bytes or more and the name without its
extension become `<name>`; at most 240 characters) and kept as its key's sample unless the
run has one (`export_failure_samples`, migration `0017_export_failure_samples`, emptied when
a run starts). The report's `failure_samples` maps each key rows still fail with to its
sample, at most 100; a receipt still keeps only the code.

## Tools

- `data_export_start {instance, restart?}`: refused without an approved `data.export`, and
  while the same generation was started and has not finished. With `restart: true`, a run that
  has not moved for a day starts again (naming and copies resume; nothing is copied twice).
- `data_export_start {instance, resume: true}`: a copy with no progress for two hours and
  lanes still open has each open lane queued again where it stands. Refused for any other
  phase, for another generation, and while the copy moved within two hours.
- `data_export_start {instance, retry: true}`: a finished run copies again only its rows not
  copied, then writes the index and the report again ([Retry](#retry-without-a-new-round)).
  Refused before the run finishes, for a dry run, while a retry is queued, and while the store
  holds a file the run has not named.
- `data_export_start {instance, requeue: true}`: each large copy still queued and quiet for
  20 minutes is queued again from its first part ([Quiet large copies](#quiet-large-copies)).
  Refused unless the run copies, retries or waits on its index.
- `data_export_status {instance}`: the approved bucket, mode and generation, the key slot, the
  run's phase and pages, the report, and notes on what to do next; for a copy stalled two
  hours, its open lanes (`open_lanes`: lane and cursor); while large copies run, each of them
  (`large_uploads`, never a path).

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
   `data_export_start {retry: true}`. A store that gained files since needs
   `data.export.round + 1`, plan, apply, start.
8. Remove `data.export` from the record when done; plan and apply unbind it. The bucket and its
   key stay with their owner.
