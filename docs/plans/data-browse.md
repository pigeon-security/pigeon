# Data browse

Data browse lists the original ingest catalog in an instance's standalone Data
Worker. The tools read catalog metadata and ingest decisions. The stored byte
streams remain in the instance's Data bucket.

## Calls

| Tool | Example arguments | Result |
| --- | --- | --- |
| `data_browse_tree` | `{"instance":"willowgraysen","limit":25}` | One level of accounts, buckets, folders, files, or archive members. Follow an entry's opaque ID with `parent`. |
| `data_browse_stats` | `{"instance":"willowgraysen","parent":"<folder-id>"}` | Scoped file and byte totals, MIME and kind counts, size buckets, largest files, sources, and top folders. |
| `data_browse_file` | `{"instance":"willowgraysen","sha256":"<64 lowercase hex characters>","view":"paths"}` | Blob metadata and one page of indexed source locations. A `sighting` ID can select an indexed entry that has no SHA-256. |
| `data_browse_run_entries` | `{"instance":"willowgraysen","run":"<run-id>","verdict":"failed","limit":25}` | Manifest entries with stored, duplicate, unchanged, failure, skip, or archive decisions and their reasons. |

Tree and stats accept `account` and `bucket` to narrow the source. An
account can encode the source connection, such as `backblaze:archive`.
Keep the instance, scope, and filters the same when passing back
`next_cursor`. File sections `paths`, `runs`, `transforms`, and
`originals` each have independent cursors. The transform views return
the recorded relationship strength. Forward transform links use the
existing original-key index. The reverse view reports when a reverse
index is unavailable. A blob shared by several source
paths contributes one path per indexed sighting.

## Coverage and rollout

The Data Worker keeps tree counts, scoped summaries, and run history in
`{store}-catalog` (binding `CATALOG`). File details also read the blob,
sighting, and hint tables in `{store}` (binding `DB`).
Logical file counts and bytes count original occurrences, including
duplicate paths and extracted members. Historical archive sightings can
identify their parent SHA, member path, index, and depth. An exact member
chain requires the corresponding manifest occurrence. Run history
distinguishes data present in the live projection from bounded read-only
replay of retained manifest parts. Missing records or parts are reported
through coverage fields.

Core resolves the approved instance and requires an explicit owner or
operator grant on it. A delegated app also needs its existing instance
tool access. Core signs a bounded request with that instance's Data Worker
key. The Worker checks the signed operation and instance binding before
reading D1 or its own manifest bucket. Error responses omit query values
and provider details. Catalog rows and names are omitted from logs.

The repository landing deploys the Core tool surface. The owner must
review and approve the Willow instance's current Data Worker plan to
create and migrate the catalog database and bind it to the Worker. Check
the new binding and reconcile pending archive deletes before requesting a
separate owner-approved cleanup with `data_catalog_cleanup: true`. The
cleanup plan lists the legacy projection tables it drops from the main
database. Inventory pending archive deletes and confirm the manifests needed
for replay are retained before approving it. Keep ingest quiesced through
cutover. After cleanup, verify that the main database accepts an ingest
write, since allocated file size can stay high when pages become reusable.
To include retained history, request `instance_plan` with
`{"instance":"willowgraysen","data_browse_backfill":true}`. The explicit
instance owner approves the plan. The replay stores checkpoints on the
existing ingest Durable Object and applies bounded, idempotent parts to
the projection. Each alarm reads at most 2 MiB or processes 256 lines
from one part, with at least two seconds between advances and a hard
12,000-tick cap. `data_browse_stats` reports replay progress, pauses,
omissions, and budget exhaustion in coverage. It also reports database sizes.
The replay pauses before writing when the catalog reaches its size
threshold. Approve a new plan to resume a transient pause. Browse calls read data without starting a replay.
Review the pinned ingest runtime and the existing Data and Jobs bindings
in the plan. Finish this rollout before reserving a shared Sites migration
stage, which limits incumbent Data Worker changes.
