# Transform links: an original linked to its transcoded copy, by name

An ingest run can link an original to the transcoded copy pigeon-cli's `transform` job already
made of it, from names alone, before reading the original. The person then chooses to copy the
originals and record the links (`link`), or to leave unread the originals whose transform exists
(`skip_transformed`), which saves cold-storage reads.

The first use: willowgraysen's DigitalOcean Spaces bucket `principal-vault-q3p1zt-backblaze-import`
(connection `do-pvault-q3p1zt-b2-import`; 3.5 TiB in cold storage, about 1.07 M objects, the media
originals), whose transform outputs are already in willowgraysen's R2, ingested from B2 bucket
`wg-2tr6qn-snapshot-2026-10-17` and its identical Scaleway copy `pigeon-spc6f1-transform`.

## The formula

pigeon-cli (`noisypigeon/pigeon-cli`) ran two jobs over the originals:

1. **`deduplicate`** (`src/commands/job/deduplicate/dedup.rs`, `place_one`) wrote one copy per
   distinct content to `<lower-case extension>/<sanitize_filename(basename)>`: directories
   flattened, the name's case kept, `-2`, `-3`, … added by `core::data::unique_path` only when a
   different file already held the name.
2. **`transform`** (`src/commands/job/transform/`), run with `--source source`, so
   `source_path = "source:<canonical extension>/"`, wrote each output to
   `<output extension>/<stem>-<sha256(source_path + "\u{1}" + relative_path)[..16]>.<output extension>`
   (`placement.rs`, `group_key`), where `relative_path` is the deduplicated name and `stem` is
   `sanitize_filename` of its stem, or `strict_stem` for spreadsheets. A spreadsheet with several
   sheets has one output per sheet, `<group>-<nn>of<tt>-<sheet slug>.csv`.

The kind map (`format.rs`: `extensions`, `canonical_extension`, `output_extension`,
`is_spreadsheet`), `sanitize_filename`, `strict_stem`, `unique_path`'s naming and `group_key` are
ported exactly in `src/ingest/src/transform_links.rs`.

Video was re-encoded with libx265 at varying thread counts, so outputs are not byte-reproducible:
the link is by name, not content.

### Evidence

The coordinator verified the formula on 14 of 14 real pairs from the buckets, for example:

| Output | `source_path` | `relative_path` |
| --- | --- | --- |
| `mp4/IMG_0869-e5f20fe8ba318438.mp4` | `source:mov/` | `IMG_0869.MOV` |
| `mp4/2025_0419_105516_007965F-ab8bb561834c3f22.mp4` | `source:mp4/` | `2025_0419_105516_007965F.MP4` |
| `jpg/2017-08-11_Delivery_Notification_for_Item_Avis_de_livraison_pour_l\x92article_1-35760027383216d7.jpg` | `source:bmp/` | `…_1.BMP` (the key holds U+0092) |

These three are the smoke suite's fixtures (`tests/smoke/transform_links.rs`), with pigeon-cli's
own spreadsheet case (`Budget (Normal, Reduced, Crisis).xlsx` →
`Budget-Normal-Reduced-Crisis-ee7a9c8a4c2e5342.csv`).

## Decisions

1. **Candidates.** For an original's key: its basename (after the last `!`, as `deduplicate` took
   it), the kinds of its extension (none: no candidates, no link), `sanitize_filename` of the
   basename, and that name with `-2` to `-5`. Each name is placed under `source:<canonical>/`
   and, when the original's lower-case extension differs from the canonical one (`jpeg`,
   `markdown`, `mkd`), also under `source:<that extension>/` (where `deduplicate` put it, which an
   explicit `--source source:jpeg/` would have read). An `.mp4` is a candidate as video (`mp4/`)
   and as audio (`opus/`).
2. **Exact and ambiguous.** A hit on the original's own name is **exact**, unless a collision
   name (`-2`…) of the same name, folder and kind was also found: then another original with the
   same basename was transformed too, and every hit is **ambiguous**. Collision-name hits are
   always ambiguous. Residual risk: if a different original with the same basename was
   deduplicated first and only its transform exists (ours failed), the plain name is taken as
   exact. pigeon-cli's report would resolve this; it is not in R2.
3. **Spreadsheets with several sheets are not linked.** Their sheet names cannot be predicted
   from the name, and the index has no key-prefix lookup (no index on `key`, and a scan of
   `index_sightings` is too costly). Only the single-output name is a candidate; a multi-sheet
   workbook counts as *no transform* and is read.
4. **The lookup is by sighting id, no migration.** A transform output is linked only when the D1
   index holds a stored (`upload` or `duplicate`) top-level sighting of it. Sightings are keyed by
   `line_id(account, bucket, key)`, a primary key, so the lookup needs each transform bucket's
   source **account**. `index_runs` is never written, so core resolves it at plan time from the
   instance's run records (`RunRecord.source` of the non-dry runs whose bucket is the named
   one) and puts `{account, bucket}` pairs in the approved job. No D1 migration, so no index on
   `(bucket, key)` and no apply for the schema.
5. **The data Worker derives the candidates.** The runner sends up to 100 of its own source's
   keys (`transform-links`, on the managed destination grant); the data Worker reads the run's
   core-written `job.json` for the approved sources, derives every candidate with the same pure
   code, and answers the stored sightings found per key. The runner never names a bucket or key
   to look up, so the grant cannot be used to probe the index. Before the data Worker has the
   route, or when D1 fails, nothing is found: originals are read as before (three failed lookups
   in a row stop asking, as for unchanged objects).
6. **Recording the link.** Each top-level manifest line carries `transform: [{bucket, key,
   sha256, size, strength}]`. Indexing a part adds an `index_hints` row per link:
   `a` = the original's SHA-256 when it was read, else `sighting:<line id>`; `b` = the transform
   blob's SHA-256; `kind` = `transform_exact` or `transform_ambiguous`; `score` 1 or 0.5. No new
   table.
7. **`skip_transformed`.** An original with an exact link is not read: recorded `skipped` with
   the new flag `transformed` (like `too_large`), counted in `transform_skipped` and
   `transform_skipped_bytes`. Unchanged objects stay unchanged (already stored). Ambiguous ones
   are read as usual; size cannot confirm them (outputs differ in size from originals by
   design), so they are recorded only.
8. **Counters** (status, checkpoint and report): `transform_exact`, `transform_ambiguous`,
   `transform_skipped`, `transform_skipped_bytes`, `transform_none` (an original of a transformable
   kind with no transform found). Objects of other kinds are not counted.
9. **Plan argument.** `data_ingest_plan` takes `transform_links: {buckets: [..], policy: "link" |
   "skip_transformed"}` (policy defaults to `link`). Each bucket must be the bucket of an earlier
   live run of the instance. The approval lists the buckets, accounts and policy. With
   `skip_transformed`, the estimate notes that the skipped share is unknown until the run. A
   continuation keeps the prior run's option. DigitalOcean (Droplet) plans only for now; the
   Backblaze, Scaleway and legacy plans refuse the argument rather than ignore it. The engine and
   the data Worker route are host-agnostic, so adding it to the Container plans is the plan
   argument alone.
10. **Unchanged objects are not looked up.** An object the index knows unchanged is recorded
   unchanged as before, without links: it is not read either way.
11. **One landing, two commits.** Slice 1 (pure) and slices 2-3 (route, engine, plan) land
   together: each commit is green on its own, and the data Worker and core deploy once.

## Where it runs

The engine (`src/ingest/src/engine.rs`) asks through `Dest::transform_links`, so any runner with
a managed destination grant (the Droplet's, the Cloudflare Container's) uses it. A legacy direct-R2
destination answers nothing.

## Phases

| Phase | What | State |
| --- | --- | --- |
| 1 | Plan; pure derivation (`transform_links.rs`), the lookup statements, smoke tests | landing |
| 2 | Data Worker route `transform-links`; manifest `transform` field and its `index_hints` rows | landing |
| 3 | Engine (`link`, `skip_transformed`, counters), runner, `data_ingest_plan` argument | landing |
| 4 | willowgraysen apply (data Worker), first small-prefix test (coordinator) | waiting |
