# Retrying failed files and skipping unchanged ones

Status: **building** (2026-11-28). Approved by the person the same day: plan, build and land.
Related: [ingest.md](ingest.md), [ingest-throughput.md](ingest-throughput.md),
[ingest-index-dry-run.md](ingest-index-dry-run.md), [multipart-enable.md](multipart-enable.md)
("Picking up skipped files"), [ingest-bytes.md](ingest-bytes.md) (shards).

## Why

On willowgraysen, bucket `wg-2tr6qn-snapshot-2026-10-17` (145,991 files, 211.4 GB) took three
runs: `20261128-b2-53426b6b6f3575734248697746656444` and `…-6f344352737450735a46426c6e69794f`
crashed, `…-6932665677586b55364c706a56747867` stopped at its cap at file 134,040. **306 files
failed** with `destination: managed destination refused HTTP 500`, in two bursts (14 files at
one instant, 186 at another, within a minute), which looks transient. A plain continuation
resumes after the checkpoint and never retries a failed file behind it; the report lists only
200 failures. And dedup is by content SHA-256, so deciding whether a file is stored means
downloading and hashing it: a re-run of an ingested bucket reads it all again.

## Design

### 1. Failed-only pick-up

`data_ingest_plan {instance, connection, continue: <ended run>, only: "failed"}` plans a new
run that takes exactly the objects still failed in that run's **chain**:

- The chain is the named run, the run its `job.resume` names, and so on (at most 64 runs); a
  sharded run stands for its shards, each with its own chain. So naming the last run of a chain
  covers the earlier crashed ones, and naming a sharded parent (or a pick-up of one) unites its
  shards. Naming one shard takes that shard's chain only.
- The source of truth is the runs' **manifest parts** (`ingest/runs/{run}/manifest/{seq}.jsonl`,
  read in order until the first missing part, four at a time), not the report, whose failures
  list stops at 200. `pigeon_ingest::pickup::Failed` reads them oldest run first: a key with a
  `failed` line in a run (a failed zip member fails its archive's key) is failed; a key a later
  run took without a failed line is not. A crashed run's parts written before its last
  checkpoint count like any other.
- The job carries the keys (`job.only_keys`, sorted), at most **2,000** per pick-up
  (`pickup::MAX_KEYS`); with more, the plan says how many remain and a pick-up of the pick-up
  takes the next ones (its chain includes the earlier runs, so finished keys drop out). The
  runner lists the prefix from the start, takes only those keys, passes over the rest unread
  and stops listing once it is past the last one.
- Safety as for `too_large`: a new approval; the job's `resume` is **fenced** (`after_key` above
  every key), so a runner image that predates `only_keys` lists nothing and stops. It is one
  unsharded run (`shards` is refused). The estimate counts only the picked keys and their
  listed bytes; the live guard sizes the grant from them.
- `only: ["failed", "too_large"]` takes both: the too-large objects of the named live run (by
  size, `job.only_over`) and the failed keys of its chain; an object is taken when either takes
  it. A continuation of a pick-up keeps its `only_keys`/`only_over`.

### 2. Skipping unchanged files by key, ETag and size

Before an object is read, the runner asks the Data Worker what the D1 index knows of it. The
**exact rule** (`pigeon_ingest::unchanged`): a listed top-level object (account, bucket, key,
ETag, size) is `unchanged` when `index_sightings` holds the row whose id is the line id of that
source (no member chain), at depth 0, decided `upload` or `duplicate` in a run that is not a dry
run (no `index_runs` row with `dry_run = 1`), whose SHA-256 has an `index_blobs` row (a live
run's proof that R2 holds the blob), and whose recorded ETag is non-empty and textually equal
to the listing's ETag, and whose size equals the listing's size.

**Trust assumption:** the provider never gives a key new bytes while keeping its ETag and size.
S3-compatible providers change a key's ETag on every write. A Backblaze B2 (or S3 multipart)
ETag is not a content hash, but it still names one write, so key + ETag + size equality still
means unchanged. `revalidate: true` on the plan re-reads and re-hashes everything.

- **Batched:** one `sightings-many` request a listing page (up to 500 keys), made by the
  lister thread, off the coordinator. The Data Worker checks the keys are of the grant's run's
  own source (its core-written `job.json`), and answers nothing (so every object is read)
  before the index migration or when D1 fails. An older Data Worker refuses the operation:
  after three failed lookups in a row the run stops asking.
- **Recorded:** verdict `unchanged`, reason `same_source`, the blob's SHA-256, BLAKE3, MIME,
  kind and key from the index; counters `unchanged` and `unchanged_bytes` (in the status, the
  checkpoint and the report; added across shards; counted as already stored in the terminal
  audit). The blob counts as seen, so a later copy of its bytes in the run is a duplicate.
- **Index:** an unchanged line makes no sighting (it would have the same id anyway) and no blob
  row; a dry run indexes nothing, as before. Dry runs use the lookup too (read-only).
- **On by default** for every run whose destination answers it (the managed destination);
  other destinations know nothing. Serial and parallel engines decide the same: an unchanged
  object is recorded in listing order, after any upload of the same blob before it.
- **Limit:** a sighting row keeps the first decision for its source (`ON CONFLICT DO
  NOTHING`). A key whose first sighting was `failed`, or whose bytes changed since, is read on
  every run until that changes. Upgrading sightings to the latest stored decision is a
  follow-up.

### 3. Estimates

An unchanged object is listed but not read. A run's measured rate (`files_per_s`, and the
status fallback) now counts the objects read (`listed - unchanged`), so an unchanged-heavy
re-run does not inflate the next plan's file rate and so its deadline. A plan still assumes
every object is read (about 70 ms each on a Cloudflare Container): a re-run of a mostly
ingested bucket ends far earlier than its deadline, which errs safe.

### 4. Transient destination errors

- **Runner:** a payload write (`put-blob`) answered 500/502/503/504, or lost in transit, is sent
  again after 0.5, 1.5, 4, 8 and 15 s (about half a minute) before the engine's own retries; a
  file is recorded failed only after that.
- **Data Worker:** the likely cause of the 500s is D1 contention: every payload write charges
  the run's budget with an UPSERT on `ingest_grants`, and each manifest part write applies a
  part of up to 5,000 lines to the index as one D1 batch. A charge that meets that batch failed
  with `?`, a 500. The charge is now tried again after 100, 400 and 1,200 ms, and when D1 still
  fails the write answers 503 (busy), which the runner retries.

## Rollout

These are runner and Data Worker changes:

1. Land (this plan's slice).
2. The person builds and pushes a runner image from the landed commit, then main proposes the
   pin: `docker build … --build-arg PIGEON_COMMIT=<rev>` and
   `CLOUDFLARE_ACCOUNT_ID=3fc9b528b7f9675254a15660a9ac78ed npx wrangler@4.166.0 containers push pigeon-ingest-runner:<short>`.
   Until the pin moves, a failed-only pick-up does nothing (fenced) and unchanged-skip is off.
3. The Data Worker changes (`sightings-many`, the charge retry) reach willowgraysen with its
   next instance plan and apply. Until then the new runner reads every object (the lookup is
   refused) and still retries 500s.
4. Then: `data_ingest_plan {instance: "willowgraysen", connection: <the B2 connection>,
   continue: "20261128-b2-6932665677586b55364c706a56747867", only: "failed"}`, approve, start.

## Phases

| Phase | What | State |
| --- | --- | --- |
| a | `only: "failed"` (chain, shards, fence, 2,000-key cap), `only_keys` in the engine | built, smoke-tested |
| b | unchanged skip: `sightings-many`, engine, counters, `revalidate` | built, smoke-tested |
| c | rates exclude unchanged objects | built |
| d | runner put-blob backoff; Data Worker charge retry and 503 | built |
| e | runner image pinned; Data Worker planned on willowgraysen; pick-up run | waits for the person |
