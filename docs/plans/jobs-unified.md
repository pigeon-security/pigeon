# Jobs: one view of everything an instance ran on temporary compute

Jobs becomes the single place, in the web console and the iOS app, for every run an instance
made on temporary compute: data-ingest runs (copy, dry run, continuation, large-file pick-up,
failed-file pick-up; on a Cloudflare Container, a DigitalOcean Droplet or a Scaleway Instance)
and the DigitalOcean runner checks. It replaces the separate Ingest view. Nothing is migrated:
each producer keeps its records, and Jobs reads them through one adapter each.

Jobs › Runs, its web view and the iOS `JobsScreen` were retired by
[console-timeline.md](console-timeline.md) phase 8 (2026-12-01): the timeline's Data group shows
the runs and offers their plans, and `/app/<id>/jobs…` and `/app/<id>/ingest…` redirect to the
space's timeline. `jobs_list` and `jobs_get` stay, read by the timeline.

## Phases

| Slice | What | State |
| --- | --- | --- |
| a | Server: `jobs_list` and `jobs_get` (adapters, sharded runs grouped, filters, viewer access), the Jobs view registered for any producer, and the "Stopped (cap)" label with its own audit outcome | landing (`ms93eyXJFezIV6cl`) |
| b | Console: the Jobs page per the approved mock-up, Ingest removed from the nav, old Ingest URLs redirect to Jobs with Kind Copy, "Plan …" buttons through a console write of `data_ingest_plan` | in progress |
| c | iOS: the unified Jobs list and read-only detail; IngestScreen removed; `ios-check` CI job | in progress |

## Server (slice a)

`jobs_list {instance, kind?, provider?, state?}` and `jobs_get {instance, id}` are tools of the
`data-ingest` capability (it holds the linked-account reads ingest needs) and read-only console
ops. They need the viewer role on the instance (`membership::tool_need`: a console read with
its read arguments only) and are bound to the instance's approved record like every instance
tool.

They are registered, with the Jobs › Runs view, whenever the instance has a job producer:

- the `jobs` capability (as today, also with `digitalocean_droplet_jobs`/`_job`), else
- `data-ingest` with Data enabled, else
- the DigitalOcean runner check (`droplet_health`).

Ingest no longer adds a view of its own. `digitalocean_droplet_jobs`, `digitalocean_droplet_job`,
`app_ingest_runs` and the `data_ingest_*` tools keep working unchanged.

### The unified row

`id`, `kind` (`copy`, `dry_run`, `continuation`, `too_large_pickup`, `failed_pickup`,
`runner_check`), `dry_run`, `continues`, `provider` (`cloudflare`, `digitalocean`, `scaleway`),
`machine` (`container`, `droplet`, `instance`), `region`, `subject` (source bucket and prefix,
or `runner check`), `state` (`queued`, `running`, `cleaning_up`, `done`, `failed`, `stopped`,
`gone`), `label` (the state in words, such as "Stopped (cap)"), `provider_state`, `outcome`,
`progress` (`files_done`, `files_listed`, `bytes_done`, `bytes_listed`, `listing_complete`,
`percent` when the listing is complete or the run is done), `estimated_usd`, `audit_status`,
`started_ms`, `ended_ms`, `revision`, `shards`.

### Adapters (`src/capabilities/src/jobs.rs`, pure; the gathering is separate)

- Runner checks: the Directory's `digitalocean.health.history` rows.
- Ingest runs: `ingest::runs` (the run index and the DigitalOcean-managed runs), deduplicated
  by run id so a DigitalOcean run appears once, with per producer:
  - Cloudflare (Backblaze) managed runs: the managed record (terminal, deadline, audit, shards).
  - DigitalOcean managed runs: the run record (stage, outcome, counts, terminal, audit).
  - Scaleway runs: the lifecycle (terminal, audit).
  - For the newest 40 runs, `job.json` (kind, prefix) and `status.json` (progress, timings),
    read in parallel from the instance's Data bucket through its link. A read that fails leaves
    the row without them; it never fails the list.
- Sharded runs: a shard row (`parent` set) is folded into its parent, whose progress is the
  shards' sum.
- Estimated cost: a Container's hours at the managed rate plus R2 requests (Class A per upload
  and listing page, Class B per existence check); a Droplet's recorded estimate; Scaleway none.

### The self-stop label

A runner stops itself shortly before its approved time ends, writing a checkpoint. That was
recorded as `cancelled`, which reads as if a person stopped it. Now:

- A stop a person asks for is recorded on the managed record (`stop_requested_ms`).
- A `cancelled` outcome without a requested stop, ending within the runner's stop margin of
  the deadline, reads "Stopped (cap)"; older records use the same time test.
- New terminal audits record a distinct outcome `stopped_at_cap` (DigitalOcean and Scaleway
  when the runner's report says stopped and no stop was asked; Cloudflare when the managed
  record has no requested stop). Old `cancelled` values still read.

## Console (slice b)

Jobs › Runs per the mock-up: search, Kind and Host segmented filters, the dense table with an
expand chevron; an ingest row expands to Run facts, Stage timings and the applicable "Plan …"
buttons, a runner check to its stage timeline, provider state and audit. A plan button makes a
console write `data-ingest-plan` (the person's passkey for the write) that calls
`data_ingest_plan`, which only creates an approval for the person's passkey; nothing runs from
the console directly. Ingest leaves the nav; `/<instance>/ingest/...` opens Jobs with Kind Copy.
Bucket connections stay in Capabilities.

## iOS (slice c)

A list of cells (bucket and status; where and a percentage), a segmented All/Copy/Dry run/
Checks picker, and a read-only detail (summary card, Run list, Slowest stages). IngestScreen and
the `ingest` area mapping go. An iOS release is needed to ship it.
