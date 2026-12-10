# Dehydrating a Data store: prove its B2 backup is complete, then let its R2 bucket go

Status: built on `claude/data-dehydrate` in three landings: (a) the freeze, the verify job and
`data_dehydrate_status`; (b) the deletion step in `instance_plan`; (c) the retire integration
and `discard_data`.

A Data store whose B2 backup ([backblaze-backup.md](backblaze-backup.md)) holds every object can
give up its R2 bucket: the bytes live on in B2 under Object Lock, and the bucket's storage stops
costing. Before pigeon deletes anything, it proves the copy is complete against a store that no
longer changes, writes that proof down where nothing can rewrite it, and binds the deletion's
approval to it.

## States

The record carries `data.dehydrate {state, since_ms, report?}`:

| State | Who sets it | What the Data Worker does |
| --- | --- | --- |
| (absent) | | everything, as today |
| `frozen` | the person, by a record change (`instance_propose`, passkey), then `instance_plan`/`instance_apply` to redeploy the Worker | refuses every write; answers mail with a temporary failure; reads work |
| `verified` | the platform, when a verify run proves the backup complete (`data_dehydrate_status` moves it) | as `frozen` |
| `dehydrated` | the platform, when the deletion step has deleted the bucket (landing b) | no `DATA` binding; every read answers `dehydrated: restore from B2` |

- A person freezes, and unfreezes from `frozen` or `verified` (removing `data.dehydrate`, or
  setting it back to `frozen`). Nobody unfreezes a `dehydrated` store: the bucket is gone.
- A person never writes `verified` or `dehydrated`; only the platform's own write does
  (Directory op `instance.dehydrate_save`): `frozen` to `verified` with the run's report,
  `verified` back to `frozen`, `verified` to `dehydrated` with the manifest. That write changes
  `data.dehydrate` and nothing else, checks the record has not changed since it was read, and
  does not bump the record's version (so it asks no fresh review); a person's next change does.
- `data.dehydrate` needs `data.backup`, the instance's Jobs audit bucket (the report's home)
  and the store in a Worker of its own (`own_worker`). The home instance's store is never
  dehydrated. `verified` carries the run's report (generation and digest); `dehydrated` also
  its manifest reference.
- Freezing is refused while work is unfinished, naming each piece: an ingest run that is not
  finished, a publishing job pending or running, historical mail import turned on, the
  current backup inventory generation still in progress. Let it finish or stop it, then freeze
  again.
- A finished ingest run (`ingest::unfinished_runs`, shared with retire): its VM is deleted, or,
  for a Cloudflare Container run, its terminal Jobs record is stored (any outcome) or its Jobs
  state has ended (`Done`, `Failed`, `Stopped`, `Gone`, past its deadline included); a sharded
  run's parent also once every shard is finished. A VM run whose VM is not deleted is unfinished.

### The freeze

The plan uploads the Data Worker with a plain-text binding `DEHYDRATE` (`frozen`, or
`dehydrated` from landing b) and says so in its step. The binding is part of the step's module
hash, so freezing and unfreezing each plan an upload; `instance_apply` refuses when the
approved binding no longer matches the record. While the binding says `frozen`, the Worker:

- answers `409 FROZEN` to ingest starts, the broker and compute registrations, the managed
  destination and its canary, archive deletion, mail backfill, the mail import endpoints and
  browse backfill: every path that writes into the store, so ingest runs, multipart publishing
  and site publishing into the store stop there;
- refuses an inbound message from Email Routing with
  `451 4.3.2 this mailbox is temporarily not accepting mail; please retry later` (the email
  handler fails, meant to reach the sender as a temporary failure so it retries; see
  Not verified);
- keeps serving reads (browse, mail reading, object reads), its backup queue and the verify job.

## The verify job

`data_dehydrate_verify {instance, min_retention_days?}` (default 30, at least 30) is refused
unless the store is frozen. It records a run (Directory setting `dehydrate_run:{instance}`,
kept 180 days) whose generation is the request time in milliseconds, and queues the first page
on the instance's backup queue (`pigeon_backup: "verify"`, carrying the backup generation the
Worker binds, so a stale Worker drops it).

Each page lists at most 48 R2 objects from its cursor. For each:

1. its SHA-256: from its key when the key is content addressed, else its R2 SHA-256 checksum,
   else by hashing it: in the page when it is at most 16 MiB, on its own queue messages up to
   156.25 GiB (see Large objects); otherwise `unreadable` (`too_large_unhashed`);
2. `HEAD` of `backup/v1/<sha256 of R2 key>/<sha256 of bytes>` in B2, which must carry the
   object's length, `x-amz-meta-sha256`, `x-amz-meta-pigeon-r2-key` (the key, base64url) and an
   Object Lock whose retain-until is at least `min_retention_days` from now;
3. one outcome: `ok`, `missing` (no copy), `mismatch` (length, hash or key differ),
   `lock_short` (no lock, or one ending too soon) or `unreadable`, with one of three reasons:
   - `too_large_unhashed`: over 156.25 GiB with its SHA-256 in neither its key nor its
     checksum, so its B2 name cannot be known;
   - `r2_read_failed`: its R2 `HEAD` failed or found it gone, or reading its bytes to hash
     them failed (on a large object, on the last attempt) or found it changed;
   - `b2_head_failed`: the `HEAD` of its B2 copy failed (a 404 is `missing`, not this).

   An `unreadable` object gets no manifest line: a store with one has an incomplete manifest,
   and is never `verified`.

The first page checks the bucket once, and every later page carries the result: the bucket is
private (`GET ?acl`), its default Object Lock is in Governance mode (`GET ?object-lock`), the
key holds only the rights the backup allows and is restricted to the bucket
(`b2_authorize_account`), and no lifecycle rule (`b2_list_buckets`, with the key's
`readBuckets`) hides or deletes anything under `backup/`: the one allowed is a rule that only
cancels unfinished multipart uploads. A failed bucket check stops the run with its reasons.

A page uploads its manifest part to B2, writes its summary and the run's progress to the Jobs
audit, then queues the next page with the totals so far. A redelivered page whose progress is
already recorded is skipped, so a resumed run does not count twice. The last page writes the
manifest's index and the report. A run stops after 100,000 pages (4.8 million objects).

The store is `verified` only when every object is `ok` and the bucket checks passed.

### Large objects

An object over 16 MiB whose SHA-256 is in neither its key nor its R2 checksum is hashed on its
own queue messages, the way the backup copy path hashes the objects it copies in parts
(`backup/multipart.rs`): one bounded range per delivery, with SHA-256's chaining state
checkpointed at a block boundary (`BackupDigest`) between deliveries. The backup copy path
keeps no SHA-256 the verify could read (its checkpoint row ends without one, and the only
other copy is B2's own `x-amz-meta-sha256`, which the verify must not trust alone), so the
verify hashes the R2 bytes itself.

- A page whose listing holds such an object writes nothing yet (no summary, manifest part,
  progress or next page). It queues `pigeon_backup: "verify_large"` with its own arguments
  (cursor, totals, bucket checks) and the objects to hash, by key, ETag and size.
- Each delivery reads the next 128 MiB of the object being hashed, as one ranged R2 `GET`
  conditional on the listed ETag, and streams it through SHA-256 without buffering it. It
  then queues the next delivery with the new checkpoint. A 156.25 GiB object takes 1,250
  deliveries. Hashing 128 MiB is far inside the Worker's CPU limit (the plan sets no
  `limits.cpu_ms`, so the platform default of 30 s applies). The limit is unchanged.
- Once every deferred object has a result, the same delivery runs the page again from the
  same cursor, with those SHA-256s. It is checked and counted then, once, like any other
  page. The run's next page is queued only after that, so a run never finishes while a
  deferred object is pending.
- The whole state rides in the message. A redelivered message reads the same range from the
  same checkpoint and sends the same next message, and the page's totals come from the
  message, as for every page, so a retry counts nothing twice. A delivery for a page that
  the run's progress already records is dropped.
- A transient read error retries the message. On its last attempt (and at once when the
  object is gone, changed or read short) the object is `r2_read_failed` and hashing goes on.
  A dead letter never stalls the run.
- The maximum, 156.25 GiB (10,000 parts of 16 MiB), is the backup copy path's own: a larger
  object cannot have a B2 copy, so it stays `too_large_unhashed`.

Keys travel in the queue messages only, as the backup's own copy messages carry them. The
Jobs audit, the report and the tool answers never hold a key.

### Manifest format

In the backup bucket, under Object Lock like every backup object:

- `backup/v1/manifests/<generation>/part-NNNNN.jsonl`, one per page (`NNNNN` is the page,
  from `00000`), one JSON line per object:
  `{"key", "b2", "size", "sha256", "content_type"?, "custom_metadata"?, "uploaded_ms"}`:
  the R2 key, its B2 name, and what restoring it needs;
- `backup/v1/manifests/<generation>/index.json`:
  `{"schema_version": 1, "generation", "layout": "backup/v1/<sha256 of R2 key>/<sha256 of bytes>",
  "parts": [{"name", "sha256", "lines"}], "totals": {"objects", "bytes", "counts", "lines",
  "newest_uploaded_ms", "min_retain_until_ms"}, "digest"}`.

`digest` is the SHA-256 of the parts' lines `"<name> <sha256> <lines>\n"` in page order. The
object names live only in B2; the Jobs audit and every tool answer hold counts and digests.

### The report

In the Jobs audit at `audit/v1/instances/<instance>/dehydrate/<generation>/`: `report.json`
(instance, generation, frozen since, requested, finished, `min_retention_days`, bucket checks,
R2 object count and bytes, the five counts with `unreadable_by_reason`
`{too_large_unhashed, r2_read_failed, b2_head_failed}` (left out when nothing is unreadable,
and absent from reports written before the reasons were counted; `unreadable` is their sum,
except in those older reports), the newest object's upload time, the shortest
retain-until, the manifest reference `{bucket, index, parts, digest}`, and why it `stopped` if
it did), `progress.json`, and one summary per page under `pages/`. None names an object. The
report's digest is the SHA-256 of its JSON.

### `data_dehydrate_status {instance}`

Answers `{instance, state, since_ms, record_report, run, progress: {pages_done,
objects_checked, updated_ms}, totals: {r2_objects, bytes, ok, missing, mismatch, lock_short,
unreadable, unreadable_by_reason: {too_large_unhashed, r2_read_failed, b2_head_failed}},
bucket_checks: {private, governance, key_rights, lifecycle}, manifest: {bucket,
index, parts, digest}, report: {finished_ms, digest, verified, stopped, newest_uploaded_ms,
min_retain_until_ms}, notes}`. When the store is frozen and the latest run's report proves the
backup complete, it moves the record to `verified` and says so (`moved_to_verified`). It never
names an object.

## The D1 databases

The B2 backup copies the R2 bucket only. The store's D1 databases (the store's own and its
catalog) are not in B2, and dehydrating keeps them: the plan says so, and nothing deletes them.

## The deletion

`instance_plan` includes the deletion only when the store is `verified` and the verify run's
report, read again from the Jobs audit, is the one the record names (same generation and
digest), proves the backup, and is still fresh: the bucket's object count and newest upload
(a full listing of the bucket, newest `last_modified`, to the second) equal the report's.
Otherwise the plan stops and says why (`... changed since the backup was verified: it holds N
objects (newest T), and the report saw M (newest T'). verify again`). A bucket pigeon did not
create is never deleted.

Its steps, after the store's usual ones:

1. `empty_data_bucket`: "delete every object of R2 bucket <bucket> (N objects): the B2 backup
   holds every object, verified at <time>, manifest digest <digest> (in B2 bucket <backup>,
   report <digest>); the shortest retain-until is <time>; the D1 databases <store> and
   <catalog> are not in B2 and are kept". Before it deletes anything it writes the report's
   digest to the ledger (`dehydrating`).
2. `delete_data_bucket`: the emptied bucket, which leaves the ledger.
3. `mark_dehydrated`: the platform's own write of `dehydrated`, with the manifest reference.
4. The Data Worker again, binding `DEHYDRATE=dehydrated` and no `DATA`: what needs the bucket
   answers `dehydrated: restore from B2`.

The step carries the report's digest, the count, the newest upload, the manifest's digest and
the shortest lock, so the approval (with the record version, as every plan's) binds them;
`instance_apply` plans again and refuses any difference. The apply steps check again that the
record is `verified` with that report and that the bucket is the store's own.

An apply that stopped part way resumes: with the ledger's `dehydrating` naming the record's
report, a bucket that only lost objects (no more than the report saw, none newer) is emptied
the rest of the way, and a bucket already deleted goes straight to steps 3 and 4. A `verified`
store whose bucket vanished without that mark stops.

While `verified` the plan queues no backup inventory; once `dehydrated` it neither creates the
bucket again nor plans its notification, multipart lifecycle rule or publisher mint (the bucket
step reads "R2 bucket ... deleted by dehydration: its objects are in the B2 backup (restore
from B2)"). A shared account tenant's deletion steps are permitted only on its own Data bucket.

## Retire

`instance_retire_plan {instance, keep_link?, discard_data?}`, for a dedicated instance and a
shared account tenant alike, decides the Data store's bucket by what is known of its B2 copy
(`retire::data_copy`):

- `dehydrated`: the bucket is gone; the instance retires as before, and the plan lists "keep
  B2 backup bucket <bucket>: the B2 backup is kept, manifest <digest>".
- `verified`, with the report the record names (read again from the Jobs audit), proving the
  backup, and fresh (the bucket's count and newest upload are the report's): the plan's Data
  step is the deletion, "delete the N objects in R2 bucket <bucket>: the B2 backup holds every
  object, verified at <time>, manifest digest <digest>".
- Any other bucket with objects, a store with no backup included, stops the plan: "Data bucket
  <bucket> holds N objects with no verified B2 copy: verify the backup first
  (`data_dehydrate_verify`), or pass `discard_data: true` to delete Data with no verified copy".
  With `discard_data: true` the step reads "..., with no verified B2 copy: discarded, as asked
  (discard_data)". The approval binds the steps, so it binds which of these it is; the apply
  plans again with the same `discard_data`.
- An empty bucket has nothing to lose and is deleted as before.
- Unless `verified`, the plan counts the bucket with one list page; a larger bucket's step reads
  "delete every object in R2 bucket <bucket> (more than 1000)" and is emptied by a lifecycle
  rule ([linked-accounts.md](linked-accounts.md), "A large bucket").

B2 is never touched. With a backup, the plan lists as kept the B2 bucket, the key's Secrets
Store slot (a tenant's claimed slot is no longer deleted) and, once known, the manifest.

This changes retire for every Data store: before, its objects were deleted with no check. The
D1 databases are as before: a dedicated instance's are kept, a tenant's are deleted with it.

## Runbook

Freeze (record change, passkey; `instance_plan`, approve, `instance_apply`) ->
`data_dehydrate_verify {instance}` -> `data_dehydrate_status {instance}` until `verified` ->
`instance_plan` (passkey) -> bucket deleted; or retire the instance.

A run that ends with anything but `ok`: fix the backup (a rescan,
`instance_plan {instance, data_backup_rescan: true}`, catches up `missing` copies; a short lock
waits for the bucket's default retention) and verify again. To give up, unfreeze.

If any object is `unreadable`, read `totals.unreadable_by_reason` in `data_dehydrate_status`
before you rescan. A rescan copies objects, and none of these reasons is a missing copy:

- `r2_read_failed` or `b2_head_failed`: usually transient (an R2 or B2 error). Verify again.
  If the count holds across runs, read the Data Worker's logs for the failing reads.
- `too_large_unhashed`: an object over 156.25 GiB with no SHA-256 in its key or checksum. No
  rescan or verify fixes it, and its B2 copy cannot exist either. Remove the object from the
  store (unfreeze first) or keep the bucket.
- A report written before the reasons were counted has none: verify again for them.

## Tests (smoke)

`tests/smoke/data_dehydrate.rs`: freezing refused while work is unfinished and the record's
rules, on both account kinds; the frozen Worker's refusals and mail's 4xx; every outcome
counted; bucket checks stopping on a lifecycle rule and on key rights; manifest parts and the
index digest; a report that names no object; a resumed run not counting twice; an object over
16 MiB with no known SHA-256 hashed on its own messages (`ok` with a manifest line against a
matching copy, `missing` with none), hashing checkpointed between ranges, `unreadable` by
reason (`too_large_unhashed` over the maximum, `b2_head_failed`, `r2_read_failed`) in the page,
totals, report and status, a retried large-object message not counting twice, a page waiting
for its deferred objects, and an older report without reasons parsing; the verify and
status tools; the plan's deletion only for a verified, fresh store, in order, its text, what
its approval binds, stale and foreign reports stopping it, resuming, and a dehydrated store's
plan with nothing to do; retire with a verified copy, unverified (stopping, and with
`discard_data`), dehydrated, with no backup and with an empty bucket, on both account kinds,
the tenant's B2 key slot kept.

## Not verified

- Whether Email Routing answers the sending server with a 4xx (rather than a 5xx bounce) when
  the email handler fails was not checked live. If it bounces, the frozen Worker needs another
  way to defer mail.
- The freshness check lists the whole bucket in the plan: a very large verified bucket makes
  for a slow plan. Retire counts every other bucket with one list page, and empties a bucket
  of more than a page with a lifecycle rule, resuming once R2 has run it
  ([linked-accounts.md](linked-accounts.md), "A large bucket").
- Nothing here ran against a live instance.
- The large-object hashing (`verify_large`) is tested through its pure parts only (what a
  page defers, the checkpointed hashing, the counts); the ranged R2 reads and the queue
  hand-off ran in no Worker before landing.
- A page's `verify_large` message carries the keys of its deferred objects and their results:
  at most 48 keys of at most 1 KiB each, inside a queue message's 128 KB.
