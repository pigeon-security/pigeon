# Archives must not stall an ingest run

Status: **building** (2026-11-28). Asked for by the person the same day: plan, build and land.
Related: [ingest-head-of-line.md](ingest-head-of-line.md) (the window and the backlog),
[ingest-throughput.md](ingest-throughput.md) (the ordered coordinator),
[ingest-bytes.md](ingest-bytes.md) (stage timings), decision 13.2 of [ingest.md](ingest.md)
(archives opened safely).

## Phases

| Slice | What | Needs | State |
| --- | --- | --- | --- |
| 1 | Document and package formats (`.docx`, `.epub`, `.jar`, ...) kept whole, never opened | runner image + pin | landing (`Wgdj_fw2PPW4dksN`) |
| 2 | Archive members through the worker pool: batched lookups, pooled uploads, the walk off the coordinator; archive timings (in the Jobs console too) | runner image + pin | built, landing |

Neither slice changes the Data Worker: the new manifest field and counter are optional, and an
older Data Worker ignores them (no new flag value, which it could not parse).

## Why

willowgraysen, run `20261128-b2-516b447a666d6d7554657259664d7653` on bucket
`wg-ooeami-snapshot-2026-10-09` (700,296 files, 989 GB, mostly media), runner `cd5a6ee`. After
9 minutes: 1,600 objects read, 1,467 recorded; 124 archives opened with 1,725 members; about 3
members a second; workers 3% busy; `parts_in_flight_max` 0; `head_blocked` 0; 3 spool files
(226 MB).

**Cause.** In `src/ingest/src/engine.rs` the parallel engine opens a zip on its coordinator
thread: `decide_ready` waits until everything before the zip is recorded, then calls
`object_staged` → `finish_file` → `open_zip`, which for each member extracts, hashes, does a
blocking `dest.head` (with retries) and a blocking `put`, recursing into nested zips. Nothing
else is decided, read or uploaded meanwhile beyond what was already in the window, so one
backup zip with many members runs at one round trip per member. And zips are detected by their
magic bytes alone, so every Office, OpenDocument, EPUB, Java or Android file (all zip
containers) was opened into meaningless XML parts, each looked up and uploaded on its own: most
of the 124 "archives" were likely documents.

## Design

### Slice 1: document and package formats are kept whole

A staged file that sniffs as a zip is classified once, when it is staged (on a worker for
listed objects, on the walk for members), by `archive::classify` reading its central directory:

- **Content first.** A signature only these formats carry is decisive whatever the name, so a
  misnamed document is kept whole: `[Content_Types].xml` at the root (Open Packaging
  Conventions: `.docx`/`.xlsx`/`.pptx` and their macro and template variants, `.vsdx`, `.vsix`,
  `.nupkg`, `.3mf`, `.xps`); a first member `mimetype` holding a media type (OpenDocument
  `.odt`/`.ods`/`.odp`/`.odg`, `.epub`); `Index/Document.iwa` (Pages, Numbers, Keynote).
- **Weaker signatures need the extension**, since an ordinary backup zip may hold them at its
  root: `META-INF/MANIFEST.MF` with `.jar`/`.war`/`.ear`; `AndroidManifest.xml` with `.apk`,
  `BundleConfig.pb` with `.aab`; `Payload/` with `.ipa`; `*.dist-info/WHEEL` with `.whl`;
  `manifest.json` or `install.rdf` with `.xpi`/`.crx`; `index.xml`/`index.apxl` with the iWork
  extensions.
- **A name alone never is**: a real zip renamed `.docx` has none of the signatures and is
  opened as before.

A container is stored whole, exactly as before (one blob, create-only), and never opened. Its
line has flag `not_opened` and a new optional field
`not_opened: {"reason": "document_container", "format": "office"}`; it takes the format's media
type when known (`application/vnd.openxmlformats-officedocument.wordprocessingml.document`,
`application/epub+zip`, `application/java-archive`, ...) and kind `document` for documents
(`archive` for software packages). It is counted in a new counter `containers_kept`, **not** in
`archives_not_opened` and not in the report's `not_opened` list, which stay for archives this
runner cannot open (tar, 7z, rar, over the spool, nested too deep). A duplicate of a container
is marked the same way. Real archives are opened as before. Both engines classify the same
way, so the serial and parallel engines still agree.

### Slice 2: archive members use the pool

The serial engine stays the reference; the parallel engine must make every decision it makes,
in the same order, and record the same lines, parts, checkpoint and report.

What the order depends on, and so what has to stay sequential:

- **Extraction and the budget.** `Budget` (entries, inflated bytes, ratio) is charged member by
  member in directory order, nested archives included, and decides which member is
  `bomb_suspect` or `too_many_entries`. So one archive is extracted and hashed by one thread,
  in order: the **walk**. It runs on a worker thread, not the coordinator.
- **Decisions.** A member's verdict depends on `seen` (earlier files and members of the run),
  its existence answer and, for a blob already uploading in this run, that upload's result. So
  the coordinator decides members in walk order, exactly as it decides listed objects: answers
  come from the batched existence-check pool (`head_many`, the D1-first path), and a member
  whose blob is uploading waits for that upload's result. A first sighting never does a
  blocking HEAD on the coordinator unless the batch for it failed.
- **Whether a nested zip is opened** depends on its verdict after its upload (a create-only
  upload that finds the blob makes it a duplicate, which is not opened; a failed upload is not
  opened). The walk asks and waits for that one answer; everything else streams.
- **Listed objects after an archive** are decided after all its members (they may duplicate
  one). They are still read, hashed and looked up meanwhile, within the window and backlog.

What goes to the pool: member **uploads** (`Task::Put`, the same path listed objects use, so
large members go multipart with concurrent parts) and member **lookups** (batched). The
top-level zip's own upload goes to the pool too; when it succeeds the walk starts
(`Task::Walk`). Only one walk runs at a time (the next archive is decided after the previous
one's members), and the walk holds one worker thread, so a pool of two or more threads always
has a thread for uploads: no deadlock.

**Bounds.** Members extracted and not yet finished (waiting for a decision or uploading) are
bounded by the in-flight window (`threads × 4`) and members over one multipart part by the
large-object bound; the walk waits for room before extracting the next member, so spool and
memory stay bounded however large the archive. The budget's `max_total_bytes` (the job's,
within the spool, or 4 times the archive's own size, whichever is more: ingest.md 13.2) bounds
the inflated bytes; a zip whose own bytes and largest member do not fit the spool together is
not walked (`over_scratch`).

**Recording and the checkpoint.** An archive's line and all its members' lines are recorded
together, in walk order, once the walk has ended and every member upload has its result, then
the archive's key becomes `after_key`. A checkpoint therefore never passes an archive whose
members are not all recorded: a crash or stop mid-archive leaves `after_key` before it, and a
continuation reads the archive again (its member blobs are then duplicates in R2). On a stop
the walk in flight finishes, as other in-flight objects do. Flags that the walk adds to an
archive's line (`unreadable`, `bomb_suspect`, `too_many_entries`) are applied at their place in
that order, so the report's lists and counts are the serial engine's.

**Unchanged:** decisions and their rules, dedupe by SHA-256, create-only writes, `Budget` and
every limit, depth limit, encrypted and symlink members skipped, unsafe paths flagged, the
write-budget stop (a member's spent grant fails the member, a listed object's stops the run).

**Timings** (`timings` in `status.json`/`report.json`, absent in older runs): `archive_walk`
(one pass per archive opened, nested included; the time the walk spends opening, extracting
and hashing, with the members' bytes; counted as worker time, so it can be the bottleneck),
`archive_wait` (time the walk waits for room or for a nested zip's answer) and
`members_in_flight_max`. The Jobs console lists `archive_walk` as "Unpack archives" with the
other stages.

Weighed and not chosen: extracting several archives at once (the second archive's verdict
depends on the first's members, so its walk would be speculative and need undoing); recording
members out of order (breaks the serial-equals-parallel guarantee and the checkpoint rule).

## Tests

`tests/smoke/ingest.rs`:

- `ingest_classifies_document_containers_by_content_and_name`: signatures, weak signatures
  needing extensions, renamed zips, unreadable directories.
- `ingest_keeps_document_containers_whole`: `.docx`/`.xlsx`/`.epub`/`.jar` and a misnamed
  document stored whole and not opened, a renamed real zip opened, a document inside a backup
  zip kept whole, counters, both engines agree.
- `ingest_archives_match_the_serial_engine`: serial against 2, 5, 16 and 64 threads, live,
  dry and with a size cap: nested zips past the depth limit, a bomb, too many entries,
  encrypted and symlink members, an unsafe path, an unreadable nested zip, a member over one
  multipart part and too large for the run, duplicates within an archive and against loose
  files before and after it, a member R2 holds, a conflict, a failing member upload, an archive
  R2 holds, a listed copy of a nested zip. Same report, lines, parts, checkpoint, blobs.
- `ingest_big_archive_does_not_stall_the_run`: 300 members with slow uploads: uploads run many
  at once (the old engine: one), the objects after the archive are read while it is unpacked,
  the archive timings count it, and the result is the serial engine's.
- `ingest_stop_mid_archive_loses_and_repeats_nothing`,
  `ingest_checkpoint_never_passes_an_unfinished_archive`: a stop while members upload; no
  checkpoint passes the archive before all its members are recorded; a continuation records
  every object once, in order.

## Shipping

The runner only: the person builds and pushes a runner image from the landed commit and
approves the pin for willowgraysen. No Data Worker change, so no instance plan. The running
run is untouched; a continuation on the new image picks up from its checkpoint.
