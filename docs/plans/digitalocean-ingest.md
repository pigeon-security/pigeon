# DigitalOcean Spaces ingest on temporary compute

The opt-in data-ingest capability plans a Spaces transfer using the instance's approved
DigitalOcean connection. Scoping comes from the saved Spaces region, bucket and prefix. A
caller can request a narrower prefix. The data capability supplies the approved linked R2
payload destination. Legacy ingest tools continue to use their stored profiles and run history.

## Delivery

1. Add a provider transport for a dedicated DigitalOcean block volume and Droplet. Give both
   resources one job-specific identity. Use the volume for bounded spool space. A timed-out
   create is reconciled by identity without issuing a second create.
2. Store the full launch scope in the passkey-approved plan. Include the source and
   destination, runner commit, volume size, runtime limit and cost assumptions. Assign cleanup
   to the Jobs maintenance tick. Persist each resource creation attempt before provider I/O.
3. Start the runner only after it mounts the approved attached volume. Use an expiring,
   one-time bootstrap ticket to deliver credentials over TLS after provisioning. Keep the
   saved read-only Spaces key and the bucket write credential out of provider user data and
   diagnostic records.
4. Keep the runner's manifests and final report with its R2 payloads. When the run finishes,
   fails, is cancelled or reaches its deadline, delete the exact owned Droplet. Confirm its
   absence before deleting the detached volume, then independently confirm volume absence.
   Export the redacted job outcome and resource usage to the private Jobs audit bucket.

The live canary requires the instance's approved Data and Jobs configuration, a bucket-scoped
R2 write credential and a DigitalOcean provisioning key with Droplet and Block Storage
create, read and delete permissions, tag creation, and DigitalOcean's required associated
read scopes. Review the exact plan and passkey approval before creating either resource.
[Block Storage API](https://docs.digitalocean.com/reference/api/reference/block-storage/)
[Droplet create scopes](https://docs.digitalocean.com/reference/api/scopes/droplet/create/)


## Plan and run

The `data_ingest_plan` tool accepts `source: "digitalocean"` and an optional narrower `prefix`.
It defaults to a dry run with a 32 GiB volume and a 30 minute deadline. Operators may
specify `scratch_gib` from 8 to 1024 and `max_minutes` from 10 to 360. For large listings,
provide `size_bytes` for a whole-prefix estimate. Archive containers are kept whole by default;
`keep_archives: false` stores extracted members only, keeping whole just the ZIPs not opened
completely (ingest.md 13.2). Large ZIP runs can request explicit `archive_inflated_gib` and
`archive_member_gib` limits, and `archive_depth` (1 to 20, default 3) opens ZIPs nested deeper.
A ZIP may always inflate to 4 times its own size, whatever `archive_inflated_gib` says; one
whose own bytes and largest member do not fit in scratch together is kept whole
(`over_scratch`). `reopen_kept_archives: true` reads and opens again the ZIPs an earlier run
stored whole without opening them completely, instead of skipping them as unchanged; with
`keep_archives: false` one now opened completely is recorded `not_kept` with its `extracted`
proof, its blob left in R2 (ingest.md 13.2). It needs the Data Worker built with it (an
instance apply); an older one reopens nothing.
Use `reopen_kept_archives: "all"` with `keep_archives: false` to reopen stored ZIPs even
when an earlier run opened them completely. The boolean `true` still reopens only
incompletely opened ZIPs. A continuation inherits its run's retention, reopen mode and depth
unless given overrides.

On DigitalOcean, `keys` selects exact source objects instead of listing a prefix. Give 1–1,000
distinct keys within the approved binding (at most 12 KiB of compact JSON); omit `prefix`,
`continue` and `only`. The plan HEADs each key. Its byte estimate and live cap use the
measured sizes, not the size of the bucket. The approval shows the count, bytes present and
missing count; the private job binds the actual list. The runner HEADs the keys again. A
missing object gets a failed manifest line, not a prefix search. To continue, give the run id
alone: its key list and checkpoint carry forward. See the [two-location Takeout example](data-delete-archives.md#two-location-takeout-run).

`size` picks the Droplet: the default `s-4vcpu-8gb`, or one of the Basic Premium Intel sizes
`s-2vcpu-8gb-160gb-intel`, `s-4vcpu-8gb-240gb-intel`, `s-4vcpu-16gb-320gb-intel`,
`s-8vcpu-16gb-480gb-intel`, `s-8vcpu-32gb-640gb-intel`. A size other than the default is
checked at plan time against DigitalOcean's own size list (`GET /v2/sizes`, through the Data
Worker's `size` command): it must be listed, available in the run's region, and have the CPUs,
memory and at least the disk Pigeon expects. The approval shows the size, its vCPU, RAM, disk
and listed hourly price, and the estimate uses that price. A continuation may name a new size.
`scratch: "local"` puts scratch in a directory on the Droplet's own disk and creates no volume;
it must fit beside 40 GiB kept for the system and the runner's build (about 172 GiB on the
240 GB size). A size other than the default uses local scratch when `scratch_gib` fits unless
`scratch: "volume"` is given; the default keeps its volume. The bootstrap checks the space
really free after the runner's build. The plan's bootstrap hash covers the script, size and
scratch mode, so a plan made before a change to any of them does not start.

If the runner's `status.json` says `failed` (or another terminal state) and no `report.json`
follows within three minutes, the run ends as failed with the runner's `last_error` and the
status's counters, and cleanup runs. A running status never ends a run; the deadline still does.
The planner reserves at least half the usable scratch space for the source archive and
processing overhead.
The estimate identifies its transfer assumptions and includes compute and volume at the
requested deadline. Confirmed cleanup can take longer than the processing deadline.

After passkey approval, the Approver invokes `data_ingest_start` as the original caller.
A maintenance tick provisions the volume then the Droplet. `data_ingest_status` tracks processing, independent deletion confirmations and audit
delivery. `data_ingest_report` reads the runner's bounded report and `data_ingest_stop` schedules
cleanup. An uncertain provider response remains in reconciliation until absence is confirmed.
