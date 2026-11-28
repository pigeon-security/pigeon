# Large files must not stall an ingest run

Status: **building** (2026-11-28). Asked for by the person the same day: plan, build and land.
Related: [ingest-throughput.md](ingest-throughput.md) (the ordered coordinator),
[ingest-bytes.md](ingest-bytes.md) (stage timings), [ingest-retry.md](ingest-retry.md)
(unchanged files), [multipart-enable.md](multipart-enable.md) (the managed multipart publisher).

## Phases

| Slice | What | Needs | State |
| --- | --- | --- | --- |
| a | Coordinator: a backlog separate from the in-flight window, a bound on large objects in flight, `head_blocked` and peak metrics | runner image + pin | landed (`mYujg_63qc7nDuOd`) |
| b | Concurrent parts of one large file: chained SHA-256 states on the Data Worker, up to 4 parts per file and 16 per runner | Data Worker (instance plan) + runner image | built, landing |

## Why

willowgraysen, run `20261128-b2-724e4b5277326a726e466b386159594e` (image `a86f756`): a re-run
of 145,991 files, ~145k of them `unchanged` (one index lookup per listing page, no download) and
~690 over 16 MiB (~28 GB) uploaded through the managed multipart publisher.

- First 3 minutes: 17,933 files, 76 large uploads, ~8 MB/s. Next ~100 s: 424 files, 6 large
  uploads, ~1.2 MB/s.
- `window_full` 269 s of 296 s; `worker_busy_share` 0.035 (64 threads ~96% idle); upload p50
  5 s, p95 10 s per call; `coordinator_wait` small.

**Diagnosis (confirmed by a smoke test that fails on the old engine).** The parallel engine
decides objects in listing order and records them in listing order, so the checkpoint's
`after_key` never passes an unrecorded object. Its one bound, `threads × 4` objects, counted
every object between listing and recording: objects being read, read and waiting for their
decision, uploading, **and objects already decided that only waited to be recorded**. A large
file at the head of the order uploads for many seconds (16 MiB parts one after another, ~3 MB/s
each); 256 objects behind it fill the window, most of them `unchanged` decisions that needed no
I/O, and the run stops until the head finishes. Few large files are then in flight at once (one
per ~211 objects in this bucket, so one or two in a window of 256), and each uploads its parts
one at a time.

## Design

### Slice a: a backlog beside the window (runner only)

The coordinator keeps two bounds instead of one:

- **The window**, `threads × 4` objects, counts only objects holding a worker's resources: sent
  to be read, read and waiting for their decision (bytes in memory or the spool), or uploading.
  An object releases its slot when it is decided without an upload, or when its upload ends.
- **The backlog**, `threads × 256` objects (at most 65,536; 16,384 at 64 threads), counts every
  object between listing and recording. A decided object waiting to be recorded behind a slow
  upload holds only its line's data (a few hundred bytes), so the backlog can be wide.
- **Large objects** (over one 16 MiB part, `LARGE_BYTES`) staged or uploading at once are
  bounded by `threads / 4`, at most 8: each holds a spool file and, while uploading, part
  buffers. Bytes stay bounded: at most 8 large files on the spool and 8 × (parts in flight) ×
  16 MiB of part buffers.

Objects are sent to be read strictly in listing order (an unsent queue). So every object holding
a slot is older than every object waiting for one, and the oldest unfinished object always holds
a slot or is next for one: the bounds cannot deadlock. Cheap objects (`unchanged`, too large for
the run) never take a slot.

**What does not change.** Decisions are still made in listing order with the same state (`seen`,
the existence answers, a later sighting of an uploading blob waiting for its result), so the
serial and parallel engines still make identical decisions, lines, parts, checkpoint, report and
stored blobs. Lines are still recorded in listing order and `after_key` still advances only over
recorded objects, so a crash or continuation never loses a file: an object decided but not yet
recorded is decided again on resume (its blob, if uploaded, is then `duplicate`/`in_r2`, as
before). Dedupe by content SHA-256 and create-only uploads are untouched. On a stop, objects
not yet sent to be read are dropped with everything listed after them; the checkpoint never
passes them.

Weighed and not chosen: recording out of order with a watermark plus a set of in-flight keys
would also unblock recording, but changes manifest order and the checkpoint format, and breaks
the serial-equals-parallel guarantee; letting `unchanged` decisions skip the order has the same
cost. Sizing the window in bytes alone would still count decided objects. The backlog gets the
throughput without either.

**Left as is (then).** A zip was opened in order once everything before it was recorded, on the
coordinator, one member round trip at a time. Since replaced: an archive is decided in order
like any object and its members go through the pool
([ingest-archives.md](ingest-archives.md)).

**Metrics** (`status.json` / `report.json` `timings`, absent in older runs):

| Field | Meaning |
| --- | --- |
| `head_blocked` | the coordinator waiting with its backlog full: everything behind the oldest unfinished object is decided and waits for it |
| `window_full` | waiting with the window full (or objects waiting for a slot), as before |
| `large_in_flight_max` | the most large objects staged or uploading at once |
| `backlog_max` | the most objects held between listing and recording |
| `parts_in_flight_max` | the most multipart parts uploading at once (slice b) |

`jobs_get` shows them beside the stage table. On the next run, `window_full` and `head_blocked`
should be small next to the elapsed time, `large_in_flight_max` near 8, and the run's pace set by
the large files' upload bandwidth rather than one file's latency.

### Slice b: concurrent parts of one file (Data Worker + runner)

Today the Data Worker's upload checkpoint (one D1 row per upload, compare-and-swap) takes parts
strictly in order, one pinned at a time, because it verifies the whole object's SHA-256 by
running the hash over each part as it arrives. That rules out concurrent parts.

**Chained states.** SHA-256 is a chain of compressions; at a 16 MiB part boundary (a multiple of
64 bytes) its state is 8 words and a byte count (`BackupDigest`). The runner, which reads the
file in order, sends with each part the state before it (`x-ingest-prefix`). The Worker computes
the state after the part from the bytes it actually received (or, for the last part, finishes
the hash and requires the object's SHA-256), and keeps parts that arrived ahead of the verified
prefix with their claimed and computed states. The prefix advances over a part only when the
part's claimed state equals the verified state before it, so the chain of states the Worker
computed covers every byte in order and the completion still publishes only bytes whose SHA-256
is the blob key. A wrong claimed state can never advance and the upload is never completable.
Parts ahead of the prefix are bounded (16), so the row stays small. Pins stay as they are: a
part's bytes are pinned before the provider write, a retry with other bytes is refused.

**Concurrency on the Worker.** Each part request reloads and re-applies its change on a
compare-and-swap conflict a few times before answering 409, so concurrent parts of one upload do
not resend 16 MiB on every collision. The R2 binding accepts concurrent `uploadPart` calls on one
upload ID.

**Compatibility.** `multipart-start` answers `parallel: 4` from a Worker that accepts concurrent
parts; an older Worker answers without it and the runner sends one part at a time, as now. An
older runner sends no prefix: the Worker uses its verified state for the next part in order, as
now. Checkpoints already open in D1 read as before (the new fields default to empty).

**Runner.** `put_multipart` reads parts in order, computes each prefix state as it goes, and
hands each part to up to `parallel` uploader threads (`immutable_multipart::send_parts`); the
first failure stops the rest and the file fails (retried as today: confirmed parts replay). At
most `parallel + 1` part buffers per file are held. Parts in flight are counted for
`parts_in_flight_max` and bounded at 16 across all of a runner's files (`MAX_PARTS_IN_FLIGHT`),
because each is a 16 MiB request the Data Worker holds in memory while it writes it: with 8
large files in flight, 16 parts rather than 32, so a Worker isolate (128 MB) that happens to
serve several of them at once stays well inside its memory.

## Rollout

- Slice a lands in the runner crate and the engine; it takes effect when the person builds and
  pushes a new runner image and approves its pin. No Worker change.
- Slice b's Data Worker change needs a willowgraysen instance plan the person approves; the
  runner side is safe to ship first (it stays serial until the Worker advertises `parallel`).
