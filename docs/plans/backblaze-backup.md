# Protected Backblaze backup

The Data Worker copies R2 object-create events to a dedicated, private bucket in an independent
Backblaze account. The credential is separate from the source-read credential and scoped to the
backup bucket. Configure Backblaze's default Object Lock retention in Governance mode before
provisioning the Data backup. The owner chooses the retention period. Use a custom application key
with `listBuckets`, `listFiles`, `readBuckets`, `readFiles`, `writeFiles`,
`readBucketRetentions` and `readFileRetentions`. The Worker verifies the exact bucket restriction
and rejects keys with file deletion, retention changes, governance bypass or unrelated access. The Worker verifies the destination's default retention
and each copied object's active lock. R2 deletions never trigger a B2 deletion. The Worker can
cancel its own unfinished multipart upload.

Each object is backed up to `backup/v1/<sha256 of R2 key>/<sha256 of bytes>`. This is needed because
Backblaze Object Lock protects versions but still permits uploads with an existing name. Changed
bytes get a new name. A retry verifies length, checksum metadata, and retention before skipping an
existing copy. Concurrent retries can add a version containing identical bytes. The upload verifies
the content hash across the R2 snapshot before publishing and uses bounded 16 MiB multipart pieces
for larger objects. The backup currently caps each multipart copy at 10,000 pieces.

A person-readable copy of the same store (every file once under its own name and type folder,
zips unpacked, mail as `.eml`, with an index of original paths) is the Data export, in a bucket
of its own: see [data-export.md](data-export.md). The export runs on the store's backup queue,
which the plan creates for an export even without a backup. Removing `data.backup` stops new
copies to the old backup bucket: the store's bucket notification is left in place, and the
Worker, with no `BACKUP` bound, acknowledges and ignores it, while the export keeps working.

### Integrity header

Every upload with a body, the single `PUT` of an object of 16 MiB or less and each multipart
`UploadPart`, carries `content-md5`: the base64 of the MD5 digest of exactly the bytes sent. It is
signed with the other headers (SigV4 signs every header the Worker sends). The bucket's default
Object Lock retention is why: an S3-compatible store refuses a PutObject or UploadPart into a
bucket with Object Lock that carries no integrity header (`Content-MD5`, or an
`x-amz-checksum-*` header where supported), and B2 answers 400. Before this header, single `PUT`s
were refused while multipart uploads went through, so a backup held its large objects and almost
none of its small ones. The SHA-256 checks are unchanged: the MD5 only lets B2 check the bytes in
transit. A single `PUT` now sends `x-amz-meta-sha256`, `x-amz-meta-pigeon-r2-key`, `x-amz-acl:
private`, `x-amz-server-side-encryption: AES256` and `content-md5`, plus the signature's `host`,
`x-amz-date`, `x-amz-content-sha256` and `authorization`.

### One check per batch

The destination check (`b2_authorize_account` for the key's scope, `GET ?acl` and
`GET ?object-lock`) runs once per queue batch, by the first message that reaches B2, and every
later message of the batch reuses it: three fewer B2 calls per object. A refused check fails
every message of the batch that needs B2, with the `config` reason. The inventory listing keeps
its behaviour.

To restore, enumerate `backup/v1/` in B2. The `x-amz-meta-pigeon-r2-key` header is the base64url
encoding of the original R2 key. Verify downloaded bytes against the final path component and verify
the decoded R2 key against the preceding component before writing a fresh Data bucket. For mutable
metadata, choose versions appropriate to the ingest run being restored. Keep the portable manifests
with the recovered blobs so provenance and catalog rows can be replayed. Retain any older same-key
backups until a protected backup and a test restore have been verified.

This transport consumes R2 notifications and can queue existing objects through the instance
plan. Use a test copy to verify large objects and retention permissions before relying on it for
bulk transfers.

## Linked instance setup and audit

A linked backup uses the same Data plan for an inline Worker or a Worker of its own. Enable the
instance's private Jobs audit bucket and its linked Secrets Store first. Re-link with Queues
Write and Secrets Store Write for backup, in addition to the permissions Data already needs.
Store the dedicated B2 credential at `DATA_B2_<UPPERCASE_STORE_NAME>`, replacing hyphens with
underscores. A store with a name of its own (`data.store` with `store_override`,
[linked-data.md](linked-data.md#the-stores-name)) uses `<UPPERCASE_STORE_NAME>_B2_KEY` instead, such as
`SPACE_TENANT_A_DATA_B2_KEY`. Name the approved backup endpoint and bucket in the Data record. The plan verifies
the Jobs bucket's privacy and refuses a linked backup until the credential exists. Review and
apply the instance plan with your passkey.

The Data Worker writes a terminal Jobs record per create event, including copied bytes,
duplicates and failures that exhaust retries. It binds only the approved private Jobs bucket in
the same linked account. The audit contains no provider credentials or object names. A backup
object deleted or replaced in Data before it could be read is logged as missing: a succeeded
receipt with nothing stored, no duplicate and no failure. (Builds before the rescan logged it as
a failure.) A multipart copy that ends without one is still a failure. Existing home backups
have no linked Jobs binding.

A failed receipt says why, in `job.reason`:

```json
{ "category": "b2_refused", "status": 400, "code": "InvalidRequest" }
```

`category` is one of `b2_refused` (a 4xx, or an answer the copy cannot use), `b2_unavailable`
(B2 unreachable, or 408, 429, 5xx, or a 400 whose code is `IncompleteBody` or `RequestTimeout`,
so the copy is retried), `source_changed`, `checksum_mismatch` (a blob that does not
hash to its key), `existing_differs`, `no_retention`, `config` (the destination, its key or its
checks), `unsupported` (a key too long, or too many parts) and `internal` (a Data, D1 or Queue
call). `status` is the HTTP status and `code` B2's `<Code>` from the error body, letters, digits,
`.`, `_` and `-` only, cut to 64 characters; either is left out when there is none. The
`<Message>` is never kept: it can echo names. A reason holds no object key, R2 key, bucket name,
URL or credential. Receipts written before reasons have none and still read.

The B2 key can also be checked and stored by the `data-backup-key-set` console write. A tenant
of a shared account backs up only through its own queues, key slot and Jobs audit bucket: see
[shared-tenant-backup.md](shared-tenant-backup.md).

## Proving the backup complete

A frozen store's backup can be checked object by object and recorded in a manifest under Object
Lock (`data_dehydrate_verify`, `data_dehydrate_status`), so its R2 bucket can go: see
[data-dehydrate.md](data-dehydrate.md). The check also reads the bucket's lifecycle rules
(`readBuckets`): only a rule that cancels unfinished multipart uploads may cover `backup/`.

## Existing objects

The instance plan includes one inventory kickoff for the approved backup configuration. The Data
Worker lists at most 48 existing keys at a time. Each successful page queues its copies and an
opaque continuation cursor. Replays are safe because the destination name identifies the exact
bytes. A queued copy includes the listed ETag and skips a replaced object so the normal R2
notification handles the new version.

The kickoff carries an inventory generation (`data_plan::backup_generation_at`): a hash of
`inventory-v1`, the destination and the audit bucket. The Data Worker binds it as
`BACKUP_GENERATION` and drops any backup message of another generation. The ledger keeps the
generation last queued (`backup_inventory`), so a plan queues the kickoff once per
configuration. Without a rescan that is all: the first generation hashes exactly what it always
has, and an existing backup is not inventoried again by itself.

## Rescan

A backup that stalled part way, or that was switched off and on again with the same bucket, needs
its inventory run again: the first kickoff for that configuration was already queued, and
objects written while the backup was off sent no notification it consumed. The owner asks for a
rescan with the plan:

```json
instance_plan {"instance": "tenant-a", "data_backup_rescan": true}
```

- The plan derives a new generation from the configuration and the ledger's rescan count plus
  one (`backup_rescans`, absent while it is 0). It uploads the Data Worker again binding that
  generation (`upload_data_worker` with `backup_rescan`), then, among the backup steps after it,
  queues the kickoff (`queue_backup_inventory` with `rescan`). The Worker's check in
  `src/data-worker/src/lib.rs` accepts the kickoff only once the upload has bound its
  generation, and the apply runs the steps in that order.
- The ledger takes the new generation and the rescan count only once the kickoff is queued. An
  apply that fails after the upload leaves both as they were: a plan without the flag binds the
  ledger's generation again, and a plan with it retries the same rescan.
- A rescan re-lists every object and copies only what B2 does not already hold: each copy finds
  its destination name and skips an object whose bytes are already there (a duplicate receipt).
  Messages of the earlier generation still in the queue, an unfinished multipart copy among
  them, are dropped; the rescan lists their objects again.
- It is refused, with the reason, when the record names no backup, when the B2 key is not set,
  or when the backup queue has no consumer yet or another one (see below). It goes in a plan of
  its own, apart from catalog replay and cleanup, and the person approves it with their passkey
  like any plan.
- Without the flag nothing changes.

The plan says:

```
update data Worker tenant-a-data from build …, copying new objects to B2 bucket example-backup-bucket and binding backup rescan 1's inventory generation before its kickoff is queued, …
rescan 1 of the B2 backup: re-list every Data object in bounded pages and enqueue each on tenant-a-data-backup; only what B2 does not already hold is copied, since a backup object's name identifies its bytes (replays are safe)
```

To finish a stalled backup: `instance_plan {instance, data_backup_rescan: true}`, approve,
apply; follow `data_backup_status`.

Runbook: after a fix to the Data Worker's backup, plan a rescan
(`instance_plan {instance, data_backup_rescan: true}`) to install it and copy what failed.

## A conflicting consumer

The plan reads the backup queue's consumers with their type (a Worker, an HTTP pull consumer)
and a Worker's script. Any consumer but the store's own Worker stops the plan, and the stop names
each one and where to remove it:

```
stop: backup queue tenant-a-data-backup: read by Worker tenant-a-old and an HTTP pull consumer, not tenant-a-data: remove them in the provider dashboard (Queues → tenant-a-data-backup → Consumers), then plan again; pigeon leaves it alone
```

pigeon never removes a consumer.

## Progress

`data_backup_status {instance, cursor?, limit?}` reads a Data store's backup and changes
nothing. An instance owner or operator may call it; a linked or tenant instance is read with its
own link. It answers:

```json
{ "instance": "tenant-a", "configured": true,
  "destination": { "bucket": "example-backup-bucket", "region": "ca-east-006",
                   "endpoint": "https://s3.ca-east-006.backblazeb2.com" },
  "key_set": true,
  "inventory": { "current_generation": "…", "last_queued_generation": "…", "rescans": 1,
                 "state": "in_progress", "updated_ms": 0 },
  "queues": { "backup": { "name": "tenant-a-data-backup", "exists": true,
                          "backlog": { "messages": 12, "bytes": 2048 } },
              "dlq": { "name": "tenant-a-data-backup-dlq", "exists": true,
                       "backlog": { "messages": 0, "bytes": 0 } } },
  "consumers": { "expected": "tenant-a-data",
                 "consumers": [{ "kind": "worker", "script": "tenant-a-data" }],
                 "conflict": null },
  "receipts": { "scanned": 100, "copied": 80, "duplicate": 15, "failed": 1, "missing": 4,
                "unreadable": 0, "bytes": { "copied": 0, "duplicate": 0, "failed": 0 },
                "last_receipt_ms": 0,
                "failures_by_reason": [{ "category": "b2_refused", "status": 400,
                                         "code": "InvalidRequest", "count": 1 }],
                "partial": true, "next_cursor": "…" },
  "notes": ["…"] }
```

- **Never a key.** The destination is the record's bucket, region and endpoint; `key_set` says
  only whether the slot holds one.
- **The inventory.** `current_generation` is what the Data Worker binds, `last_queued_generation`
  what the ledger last queued. `state` is `not_queued` until those match, then `in_progress`
  while the Data Worker's progress for that generation says a continuation cursor remains,
  `finished` when the listing ended, and `unknown` with no progress for it. The Data Worker writes
  that progress after each page it has enqueued, beside the receipts at
  `audit/v1/instances/<instance>/backup-inventory/<generation>.json`; it holds the state and a
  time, never the cursor or an object name. A build before the rescan writes none.
- **Backlog.** Each queue's average backlog over the last ten minutes, from the provider's
  analytics (`queueBacklogAdaptiveGroups`), when the instance's link may read them (Account
  Analytics Read); otherwise a note says so.
- **Receipts.** One bounded page of the Jobs audit receipts (100 by default, 200 at most):
  copied, duplicate, failed and missing, their bytes, and the newest receipt's time.
  `failures_by_reason` groups the failed ones by reason (category, status and code, as in the
  receipt), most frequent first; a failed receipt from before reasons counts under `unknown`,
  a category this build does not know under `other`, and past 32 groups the rest count under
  `other`. `partial` is
  true when more pages follow or this page followed a cursor; pass `next_cursor` back as `cursor`
  and add the pages up. A receipt is one terminal attempt, so a retried copy can count twice.
- **Consumers**, as in the stop above.

The home instance keeps no Jobs receipts and its queues are read with the home token in its
plan, so its answer holds its configuration and ledger only.

## Large objects

Data plans that bind the backup producer break a large object into separate Queue deliveries.
D1 records the source ETag, serialized SHA-256 state, multipart upload ID, and confirmed part
ETags. Each delivery hashes or uploads at most one 16 MiB range. A lost response retries the
same part. The Worker compares the final uploaded digest before publishing the completed B2
object and writes the terminal Jobs receipt after checking its active lock. Completed object keys
are never deleted. Exhausted retries cancel only the known unfinished upload and report whether
cleanup was confirmed. In Backblaze, set a lifecycle rule to cancel stale unfinished multipart
uploads, which also covers an interrupted initiation whose upload ID never reached the Worker.

For an already provisioned Data Worker, review and apply the instance plan again to install the
new build and D1 migration before testing the resumed path.
