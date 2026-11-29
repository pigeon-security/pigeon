# Scaleway connections on a Cloudflare Container

Status: **building** (2026-11-29). Asked for by the person the same day. Related:
[scaleway-ingest.md](scaleway-ingest.md) (the Scaleway Instance host),
[ingest-bytes.md](ingest-bytes.md) (the Container runs, sharding),
[ingest-key-scope.md](ingest-key-scope.md) (owning-account source keys).

## Goal

Run an ingest from a named Scaleway connection on the instance's Cloudflare Container, the way
Backblaze connections run, as an alternative to a Scaleway Instance. The default stays the
Scaleway Instance.

## Usage

```json
data_ingest_plan {"instance": "willowgraysen", "connection": "<scaleway connection>",
                  "host": "cloudflare", "prefix": "...", "size_bytes": 0, "objects": 0}
```

`host` takes `"scaleway"` (the default: a Scaleway Instance) or `"cloudflare"` (a Cloudflare
Container). It is accepted only with a named Scaleway connection and refused everywhere else.
With `"cloudflare"` the plan takes the Container plan's arguments (`shards`, `continue`, `only`,
`revalidate`, `max_live_bytes`, `dry_run`, `fingerprints`) and the run uses the Container's
start, status, activity, watchdog, stop, report and Jobs list, as a Backblaze run does.

## Findings

- **The runner image.** The Container's image is the instance's one pinned runner
  (`data.ingest.connections.<a Backblaze connection>.runtime`), which the Data Worker deploys
  and reports from `/ingest/ready`. A Scaleway run on the Container uses that same image, so no
  record change is needed. An instance with no Backblaze runtime pin has no Container; the plan
  says so.
- **The source key.** A Scaleway connection's read key is held in the owning account (state
  `owning_account`); the Data Worker's source-credential grant reads it. The Data Worker's
  Container start accepted only a Backblaze owned source (`owns_backblaze_source`), which it
  opened and put in the Container as `SOURCE_KEYS`. A Scaleway Instance run instead gets a run
  grant (`INGEST_MANAGED_SOURCE`): the runner asks the Data Worker to list and to sign single
  object URLs, and never holds the Scaleway key. The pinned runner (revision 1580c6ed) already
  reads that grant. So the Container needs only the Data Worker to pass a run grant through:
  `Start.managed_source`, checked (instance, run, prefix, a Scaleway S3 source, this Worker's
  origin, no keys) and put in the Container's environment. A Data Worker without this code
  ignores the field, so the platform asks `/ingest/ready` for `granted_source: 1` before it plans.
- **Scratch.** The Container spools at most 16 GiB (`SPOOL_BYTES`); the Instance has 200 GB.
  An archive's inflated tree is capped by the free spool, and an object larger than the free
  spool is hashed while streaming and copied by a second read, never opened. Large archives
  that an Instance run would open are kept whole and not opened on the Container.
- **Egress.** Scaleway charges for Object Storage egress out of the region: 75 GB free a month,
  then 0.01 euro a GB (Scaleway's pricing page and FAQ, as found by web search on 2026-11-29;
  the page itself could not be fetched from this session, so it is marked as an assumption).
  Every byte read leaves Scaleway, unique or not. An Instance in the region reads for free.

## Phases

| Phase | What | State |
| --- | --- | --- |
| 1 | `host` argument, plan through the Container path with a Scaleway source | done |
| 2 | Data Worker passes the run grant into the Container; `granted_source` in ready | done |
| 3 | Estimate: Scaleway egress, Container scratch note; approval lines | done |
| 4 | Audit kind `scaleway-ingest` for these runs; smoke tests | done |
| 5 | Land; the person applies willowgraysen's instance plan to redeploy its Data Worker | waiting |

## Deploying

The platform half deploys on landing. The Data Worker half reaches willowgraysen only when its
instance plan is applied, which redeploys the Data Worker (and rotates `DATA_KEY`, so no run may
be live then). Until then the plan answers `missing` with that step.
