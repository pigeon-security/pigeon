# Ingest: stuck multipart starts, and faster tiny files

Status: **building** (2026-11-29). Asked for by the person the same day: plan, build and land.
Related: [ingest-head-of-line.md](ingest-head-of-line.md) (large files in flight, concurrent
parts), [ingest-retry.md](ingest-retry.md) (5xx and transport retries),
[multipart-enable.md](multipart-enable.md) (the managed multipart publisher),
[ingest-throughput.md](ingest-throughput.md) (threads, shards).

## Phases

| Slice | What | Needs | State |
| --- | --- | --- | --- |
| 1 | A `multipart-start` that finds its slot left starting reclaims it after a lease; the runner waits a pending initiation out | Data Worker (willowgraysen plan/apply, no run live) + runner image | landed (`1SnBAKZQN7kB8FQM`) |
| 2a | Connection reuse: checked (already pooled); pools sized to the most worker threads | runner image | landing with 2b (`kJJ6n06Sjp2_wcKh`) |
| 2b | Up to 4× worker threads (256 at most) for objects up to 256 KiB; bigger ones keep the job's threads and window | runner image | landing (`kJJ6n06Sjp2_wcKh`) |
| 2c | `put-many`: up to 64 small payloads in one signed Data Worker request, per-item results, fallback to single puts | Data Worker (willowgraysen plan/apply, no run live) + runner image | built, landing |

## Why

willowgraysen (runner `5cf91db`), bucket `wg-grmwyl-deduplicated-misc`: 162,634 files,
110.8 GB, a long stretch of ~2 KB files.

- One container, 64 threads: ~90 files/s, CPU ~8 %, `worker_busy_share` ~0.5. Per tiny file the
  B2 open is ~200 ms, the existence check ~200 ms (batched `head-many`) and the upload through
  the Data Worker ~500 ms (p95 1 s): latency bound, ~0.7 s of round trips per file per thread.
- 8 shards (512 threads): ~215 files/s combined, upload p50 1 s, p95 5 s (the Data Worker under
  load), done in ~4 min.
- In the 8-shard run five large files (21 MB to 812 MB) failed with
  `managed multipart-start refused HTTP 409: upload initiation unresolved`. Nothing was written
  twice.

## Slice 1: a stuck multipart start

**Cause.** `multipart-start` inserts the slot's row as `Starting`, charges the run's budget,
creates the R2 upload, then swaps the row to `Open`. Any failure between the insert and the swap
left the row `Starting` for good: a budget charge that still failed after its D1 retries, an R2
error creating the upload, or the request dying (the runner's 90 s timeout under load). The
runner's new 5xx/transport retry then sent the same start, which found its own half-done
initiation and was refused with 409 "upload initiation unresolved", twice, and the file failed.

**Design.** The start's state machine moves into `pigeon_ingest::immutable_multipart::start`,
generic over a `Slot` (the row with compare-and-swap on its text, the bucket's HEAD, upload
create and abort), so the smoke suite runs the same code in memory that the Data Worker runs over
D1 and R2.

- `Saved::Starting` carries `since_ms`. A start that finds the row starting within
  `STARTING_LEASE_MS` (30 s; an initiation takes seconds) answers 409
  "upload initiation unresolved" as before.
- Past the lease, or with no `since_ms` (a row from before this change), it reconciles: an R2
  object with the earlier initiation's write identity is ours (row `Published`, answered
  published); another object at the key is answered 412 (row `Closed`); otherwise the row is
  replaced by a fresh `Starting` by compare-and-swap, keeping the earlier write identity, and
  this request initiates. Of two concurrent reclaims only one swap succeeds; the other reads the
  row again and answers 409. An original start still running loses its own swap to `Open`,
  aborts its upload and answers 409 "multipart initiation checkpoint changed".
- An upload the dead request may have created has an ID no one holds: it can never be completed
  (only the signed create-only completion publishes), so nothing is published twice; R2 expires
  it. The reclaim charges the budget again, as failed writes already are.
- A failed budget charge or upload creation now removes the `Starting` row (by
  compare-and-swap) before answering, so the next try initiates at once.
- The runner: a `multipart-start` refused with 409 and one of the pending-initiation states
  ("upload initiation unresolved", "another initiation is in progress", "multipart initiation
  checkpoint changed") is sent again after `STARTING_PAUSES_MS` (1, 3, 8, 15, 25 s: ~52 s, past
  the lease), rather than after the two short conflict pauses. Other 409s are unchanged.

**Tests.** `ingest_multipart_start_reclaims_a_stuck_initiation`: a retry within the lease waits,
after it reclaims and opens (charged once more, earlier write identity kept); an old row without
`since_ms` is reclaimed at once; a stale row whose object is ours is published, another's 412;
two concurrent starts of a fresh slot and two concurrent reclaims each make one upload; an
original start that loses its row aborts its upload; failed creation and a failed or refused
charge free the slot.

**Going live.** The Data Worker part needs a willowgraysen instance plan/apply, which rotates
`DATA_KEY` and so breaks any run in progress: apply only with no run live. The runner part needs
a new runner image and its approved pin. Either half alone is safe: an older runner gets the
reclaim on its next start after the lease; a newer runner against an older Data Worker waits
~52 s and then fails as before.

## Slice 2a: connection reuse (checked)

The runner's four ureq agents (the S3 client, the Data Worker destination, the owning-account
signer and the signed downloads) already keep idle connections per host, and every hot path
reads its reply to the end, which is when ureq hands a connection back. ureq's TLS config is
one process-wide rustls config, so TLS sessions resume. Measured against a local server
(64 threads, 3,200 small POSTs, a fifth of them refused with 404, same agent settings):
64 connections with the pool, 65 when refused replies are dropped unread, 1,198 with ureq's
default of one idle connection. So the ~0.7 s per tiny file is the round trips themselves, not
handshakes.

The one change: each agent kept at most 128 idle connections per host, fewer than the 256
worker threads slice 2b can run, so past 128 threads connections would be closed and reopened.
The pools are now sized to `engine::MAX_THREADS` per host (twice that in all).

## Slice 2b: more workers for small objects

The parallel engine runs `workers(threads)` = 4 × the job's threads (256 at most) worker
threads. The job's threads still bound everything that costs CPU, memory or bandwidth:

- A read or upload of an object over `SMALL_BYTES` (256 KiB) holds one of `threads` gate
  permits, so those run at most `threads` at once as before; small ones need none.
- The window of objects holding resources grows to `workers × 4`, but objects over
  `SMALL_BYTES` may fill only `threads × 4` of it, as before; large ones (over one multipart
  part) stay bounded at 8. The memory budget, the spool and archive members' credits are as
  before.
- Archive walks need no permit (one runs at a time), so a member's upload never waits on a walk
  holding one.

So a stretch of ~2 KB files keeps four times as many round trips in flight from one container
(64 threads → 256 workers), where CPU was ~8 % and memory per small object is a few KB.
`timings.workers` reports the workers run, and `worker_busy_share` is over them. The Data
Worker sees up to four times the requests per container: with many shards it saturates sooner
(8 shards at 512 threads already showed upload p95 5 s); the 5xx/transport retries absorb that,
and slice 2c cuts its requests.

**Tests.** `ingest_small_objects_use_extra_workers_and_big_ones_do_not`: a job of 4 threads has
16 small objects open at once, but never a fifth object over `SMALL_BYTES`; the report and blobs
equal the serial engine's. The existing serial/parallel equivalence tests run at 256 workers.

**Going live.** A new runner image and its approved pin.

## Slice 2c: `put-many`

A tiny file's upload is one Data Worker request of ~500 ms (p95 1 s; 5 s with 8 shards), most
of it the budget charge (a D1 round trip) and the R2 write, not bytes. `put-many` carries up to
64 of them in one signed request.

- **Wire** (`managed_destination`): a 4-byte big-endian header length, the header
  `{"items": [{key, sha256, blake3, size}]}`, then the payloads in order. 1 to 64 items, each at
  most 256 KiB (`PUT_MANY_ITEM`, the engine's small size), 4 MiB in all; anything else, or bytes
  that do not add up, is refused whole (400). The reply is one `{status, created, error}` per
  item, in order.
- **Data Worker**: each item exactly as `put-blob` would answer it alone. A key or digest
  outside the grant is 403 before any charge. The admitted items are charged at once
  (`CHARGE_MANY_SQL`: `n` writes and their bytes, only if all fit); when that is refused (the
  budget's end), they are charged one by one in order, so the same items are admitted as by
  single puts. Each is then checked against its digests (422), written create-only with the
  same metadata, and on a conditional miss compared with the object there (200
  `created: false`, or 409). The writes run concurrently. No index rows: as for `put-blob`,
  only manifest parts index.
- **Runner**: a write of up to 256 KiB goes through a `Batcher`. At most 16 `put-many`
  requests are in flight; a thread whose write is still queued sends the next batch when one is
  free, so a lone write goes at once (no timer) and batches grow only while requests are slow.
  A whole request that fails with 5xx or in transit is sent again as a single write is
  (create-only, so safe); each item's result is that item's, so a failed item is tried again
  alone by the engine's retry and the ones that succeeded are not sent again. An older Data
  Worker answers the unknown operation 403: the runner then writes every payload alone, for
  the rest of the run.

**Tests.** `ingest_small_payloads_are_written_in_batches`: the body round-trips and is refused
when truncated, padded, empty, over 64 items, over 256 KiB an item or 4 MiB in all, or when a
size lies; item results map to `put-blob`'s answers (`Exists`, `Exhausted`, refusals); with one
request in flight a lone write goes alone and the seven queued behind it go together, one of
them failing alone; and a 64-thread run through the batcher equals the serial run (report,
manifest lines, blobs) while the flaky blob is the only write sent more than once.

**Going live.** Data Worker first (a willowgraysen plan/apply with no run live: it rotates
`DATA_KEY`), then the runner image and its pin. A new runner against the old Data Worker falls
back to single writes after one refused request.
