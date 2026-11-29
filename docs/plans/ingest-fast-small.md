# Ingest: stuck multipart starts, and faster tiny files

Status: **building** (2026-11-29). Asked for by the person the same day: plan, build and land.
Related: [ingest-head-of-line.md](ingest-head-of-line.md) (large files in flight, concurrent
parts), [ingest-retry.md](ingest-retry.md) (5xx and transport retries),
[multipart-enable.md](multipart-enable.md) (the managed multipart publisher),
[ingest-throughput.md](ingest-throughput.md) (threads, shards).

## Phases

| Slice | What | Needs | State |
| --- | --- | --- | --- |
| 1 | A `multipart-start` that finds its slot left starting reclaims it after a lease; the runner waits a pending initiation out | Data Worker (willowgraysen plan/apply, no run live) + runner image | built, landing |
| 2a | Connection reuse: the runner's B2 and Data Worker agents keep and pool connections sized to the thread count | runner image | planned |
| 2b | More threads when recent objects are small and CPU idle, bounded in memory and large files in flight | runner image | planned |
| 2c | `put-many`: several small payloads in one signed Data Worker request, per-item results, fallback to single puts | Data Worker + runner image | planned |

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
