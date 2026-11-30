# Ingest runs that go silent

A willowgraysen Backblaze run (20261128-b2-6144…, runner f00e4df, Cloudflare `standard-4`)
copied for about five hours at 40–74 MB/s, then:

- about 02:5x UTC five large files failed with `destination: managed multipart refused HTTP 500`;
  the runner kept only the status code, not the Data Worker's reason;
- from 02:56 `status.json` stopped changing and uploads (TX) fell to 0, while reads (RX) held at
  about 30 MB/s for 14 minutes with flat memory and disk: one object larger than the free spool
  (about 25 GB), read hash-only (`stage()` keeps no copy when the object does not fit);
- from about 03:10 network, CPU, memory and disk all fell to about 0; the Data Worker saw no
  `/ingest/destination` request; the Container page showed no logs; the job said `running` until
  it was stopped by hand.

## What the record proves

`jobs_get` for the run: `head_blocked_ms` 16,728,280 of 18,758,221 elapsed (89 %),
`backlog_max` 16,384 (64 workers × 256): the backlog was full. Objects are recorded in listing
order, so while the over-spool object at the head was read, every object behind it was decided
and waited to be recorded; once 16,384 waited, nothing new was read. That is why uploads fell to
0 at 02:56 while one read went on, and why the status did not move (it was written only as
top-level objects were recorded).

What happened at 03:10 is not proven. The hash pass had ended (RX fell), and the next step for
that object is a request to the Data Worker (an existence check, then `multipart-start`), which
never arrived. The candidates the code allows:

1. **A worker thread panicked.** A panic inside a task kills that worker without a `Done`
   message; the coordinator then waits for the object forever (it polls every 200 ms, so no CPU
   or network), and the run idles until its deadline. Proven possible by a test (slice a).
2. **The process ended** (memory fell to about 0 too), but then the Durable Object should have
   seen the container stop and failed the run within minutes; it did not, so this is less likely.

No Rust code on the path is known to panic for a 25 GB object; the panic text would have been on
stderr, and the Container application was created with logs off (below).

## Slices

| Slice | What | State |
|---|---|---|
| a | Runner and engine: a panic in any worker, existence-check or part thread fails that file (retried first) instead of hanging the run; multipart requests retry 5xx and transport errors for about 30 s like single writes; every refusal records the Data Worker's reason (status and a short sanitized message, no upload ID or URL) in the failure line, the report and `last_error`; `status.json` is written every 30 s whatever is recorded, with live bytes read and sent and objects in flight; a stall watchdog fails the run with a clear error when nothing moved for 15 minutes and exits non-zero; one progress line every minute and every failure on stdout, and the last lines in the failed status | built |
| b | The over-spool path through concurrent multipart, end to end, in the smoke suite | built |
| c | Data Worker: multipart errors answered as JSON 500 with a sanitized reason, not the runtime's bare one, and logged; the run's Durable Object fails a run whose container still runs but whose timed status (one with `activity`) has not changed for 20 minutes, writing a `failed` status with the reason; the terminal record sent to Jobs carries the status's last error and last ten log lines (Jobs keeps it in the run's state; the content-addressed audit record's schema is unchanged) | built, second commit (live only after a willowgraysen plan and apply; the apply rotates `DATA_KEY`, so no run may be live) |

| d | The second run (20261129-b2-3850…, runner f00e4df) stopped at the same object: reads fell from about 190 Mbit/s to about 0 over 6 minutes on the giant file's hash pass, with no Data Worker request after. A stream that trickles (bytes keep coming, too few to finish) never trips a read timeout, and the old runner then waits for that one object for ever. Now every source read is paced: under 1 MiB in 2 minutes spent waiting on it is a stall, and the read carries on from the byte it reached with a ranged request (`Source::open_at`: a `Range` on the managed source's presigned URL, a signed `Range` on the S3 source, only a 206 from exactly that byte), up to 8 times, before it fails and is retried whole. Both the hash pass and the verified re-read of an object larger than the spool do so | built, landing 2 |

| e | The DigitalOcean run (32 threads, a 100 GiB volume, spool 80 GiB): up to eight 50 GiB objects were spooled at once, each checked only against the free space when its read began, so eleven failed with ENOSPC after about an hour each (some 700 GB read and thrown away); then nothing was recorded for 75 minutes and the watchdog failed the run, which wrote no `report.json`, so the audit showed zeros. Now: **spool admission** (`admission.rs`): a listed object staged on disk has its whole size reserved by the coordinator, in listing order, before it is sent to be read; one that does not fit yet waits (not sent), while the objects behind it that need no spool file (in memory, else hashed only) are read meanwhile, a slot kept for it. An archive member reserves its declared size before a byte is inflated: one larger than the spool fails at once (`too large for scratch: N bytes > spool M bytes`), one whose room is held by files waiting on its own walk fails at once, else it waits for room that is sure to come back (no listed object is admitted meanwhile). Reservations are tickets released when the last handle drops (the spool file, the task), on every path. The runner's spool capacity is its budget within the disk's real free space (statvfs, its own files counted as free) less a margin (a twentieth, at most 1 GiB). Fixed with it: inflating and hashing archive members count as progress (`activity.bytes_extracted`), so a walk over a large member is not taken for a stall; existence answers an object read and not yet decided waits for are no longer thrown away when the answer table is trimmed (a full backlog could lose them as fast as they came, and recording would not advance); a signing request that panics gives its slot and keys back. A failed run (an engine error, or the watchdog) writes `report.json`, state `failed`, with the counters it recorded and `error`; the engine first writes its open lines and checkpoint (not after a failed control write), so a continuation goes on from it. Only the runner's session writes it (`engine::run_last`): the report is create-only, and a session the same run resumes after must leave it | built |

`jobs_get` shows the status's `activity`, `status_updated_ms` and `log` beside `last_error`.

## Not proven

- Why the Data Worker answered 500 on the five large files. The handler's `?` paths (D1 load
  or compare-and-swap, R2 `uploadPart`, an invalid part receipt) all become the runtime's bare
  500. One candidate: every part rewrites the whole checkpoint row and compares the old one
  (`UPDATE … WHERE body = ?`), about 110 bytes per verified part, so a 25 GB object (about 1,500
  parts) moves about 330 KB per part request and the upload as a whole O(parts²) bytes through
  D1, with up to 8 large files × 4 parts at once. Whether D1 refused that (statement or row
  limits, or load) is not shown by anything recorded; slice c's error text will say next time.
  Storing parts in their own rows would need a D1 migration and is left until the text proves
  it.
- Whether the 03:10 stop was a panic. The watchdog and the panic hook's log line in the failed
  status will say next time.

## Decisions

- **Watchdog in the runner, not the coordinator.** A stuck thread inside the engine's scoped
  threads keeps the scope from returning, so only a separate thread can end the process. It
  writes the terminal `failed` status itself (from the engine's last status, under the same lock,
  so it never overwrites a later terminal status) and exits with code 1. Progress is any byte read
  from the source, any byte handed to an upload, or any object recorded; a hash-only read of a
  giant file and a long multipart upload both count.
- **Status on a timer.** The coordinator wakes every 200 ms anyway; it writes `status.json` every
  30 s with a `live` block (bytes read and sent this session, objects in flight, large in flight,
  backlog, last progress time). Counters still move only as objects are recorded, so a percentage
  stays honest; `live` says the run is alive.
- **Log lines carry no names.** Object keys can be personal (file names), so stdout lines and the
  log tail carry counts, sizes and errors with keys removed. Container logs stay **off** on the
  ingest application (`data_ingest_runtime.rs` creates it with `"observability": {"logs":
  {"enabled": false}}`, as docs/plans/observability.md decided for containers). To see them in the
  Cloudflare dashboard the person would turn them on for that application
  (`PATCH /accounts/{account}/containers/applications/{id}` with
  `{"observability": {"logs": {"enabled": true}}}`); this plan does not, and the log tail in the
  failed status covers the case that matters.
- **Error text is bounded and sanitized** by one function used by the runner: printable ASCII,
  at most 160 characters, cut at the first URL or query, long tokens (24+ letters, digits, `-`
  or `_`, as upload IDs are) replaced by `…`.

## Ships

Slice a and b: a new runner image and an approved pin. Slice c: a willowgraysen plan and apply
with no run live (the apply rotates `DATA_KEY`, which breaks a run in progress).
