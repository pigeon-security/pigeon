# Scaleway ingest for shared account tenants

Status: built. Extends [shared-tenant-ingest.md](shared-tenant-ingest.md) (DigitalOcean) and
[scaleway-ingest.md](scaleway-ingest.md) (the Scaleway Instance host).

## Goal

A tenant of a shared Cloudflare account (`shared_sites: true`) can run **Scaleway** data ingest
into its own `{instance}-data`, with the runner on a temporary **Scaleway Instance** next to the
bucket (`host: "scaleway"`, the default), brokered by its own Data Worker. Each tenant's
connection is independent, even in the same Scaleway project as another instance: its own
compute slots and generations, its own staged source slot, bound only into its own Data Worker,
never readable, writable or rotatable by another instance or the incumbent.

The Cloudflare Container host (`host: "cloudflare"`) stays refused for tenants, as do Backblaze,
any `ingest_runtime`, backup, email and mail import.

## Decisions

1. **Record.** `tenancy::profile_problem` admits `data.ingest.connections.<name>` with
   `provider: "scaleway"` (`project`, `region`, `bucket`, optional `prefix`) beside DigitalOcean
   ones, and their `source_generations`. Nothing else is needed: the compute key's scope is the
   connection's `project`. Still refused: the single-source `data.ingest.scaleway` field (its
   `INGEST_SCALEWAY_*` slots are hand-made Worker secrets, not derived claims), Backblaze, and
   any Container runtime. `instance.record_save` and admission use the same rules and the
   same claims, so a record whose namespace overlaps another instance's is refused at save.
2. **Claims.** `tenancy::secret_resources` adds, for each distinct Scaleway project the record
   connects, a `Kind::SecretPrefix`
   `SCW_COMPUTE_<UPPER(hex(sha256("<instance>:<project>")[..12]))>_`
   (`tenancy::scaleway_compute_prefix`, the same derivation as `ComputePin::binding` without its
   generation). Two tenants in one project hash different instance ids, so their prefixes are
   disjoint (and the same length, so neither holds the other); `overlaps` refuses any collision.
   Each staged source is the `Kind::Secret` `INGEST_SRC_<sha256(instance, account, connection,
   scope, generation)[..40]>`, exactly as for DigitalOcean: `connections::owned_bindings`
   already derives it for Scaleway connections. The account's Secrets Store claim is as before.
3. **Plan steps.** `permit_step` lets a tenant's `UploadDataWorker` bind `scaleway_compute` only
   when the registry is for this account, names a Cloudflare store id, and every pin's slot
   (`pin.binding(<this instance>)`) is covered by a claim in the proof; `permit_tenant_step`
   also requires the store to be the recorded one and checks each pin slot with
   `permits_secret`. `ingest_runtime` stays refused.
4. **Out-of-plan writes.** `scaleway_compute::{store, store_check, save/check_write}` call
   `tenancy::require_secret` for the next slot, and the Directory's `scaleway.compute.activate`
   accepts a generation in a shared account only when `Group::permits_secret` allows its slot
   and the store is the recorded one, as `digitalocean.compute.activate` does. The staged source
   key is `connections::store_owned`, already checked.
5. **Run path.** Planning a Scaleway connection with `host: "cloudflare"` is refused for a tenant
   (`scaleway_source::record_host`). The Instance path needs nothing new: the compute registry,
   the owning-account source, the managed destination grant and the Jobs audit bucket are all
   per instance; the broker is the tenant's own Data Worker, which binds only its own slots.

## Steps for a tenant

1. Re-link the tenant if its link lacks **Secrets Store Write**, **D1 Write** or, for the minted
   publisher, **Account API Tokens Write**.
2. Propose the record change (owner approves):

   ```json
   "data": { "placement": "own_worker", "multipart_mint": true,
             "ingest": { "connections": { "<name>": { "provider": "scaleway",
                 "project": "<project-uuid>", "region": "<fr-par|nl-ams|pl-waw>",
                 "bucket": "<source-bucket>", "prefix": "<prefix/>" } } } }
   ```

3. Set up Jobs from the Capabilities console (`{instance}-jobs-audit`, or `{store}-audit` for a store with a name of its
   own: set `data.store` first, [linked-data.md](linked-data.md#the-stores-name)).
4. Save the Scaleway Object Storage read key for the connection, plan and approve (the store is
   created if there is none, the claims reserved, the publisher minted).
5. **Use owning account** for the connection (sets `source_generations.<name>`), then **Set**
   the read key: it is stored in its `INGEST_SRC_…` slot.
6. **Store compute key**: `PROJECT_ID:SECRET_KEY` of a Scaleway IAM application limited to
   Instances and Block Storage in the project. It goes to
   `SCW_COMPUTE_<scope>_<GENERATION>`, where the generation is
   `sha256("pigeon-scaleway-compute-v1:<instance>:<project>:<previous generation>")[..24]`,
   and is registered under the same passkey.
7. Plan and approve again to bind the source slot and the compute generation into
   `{instance}-data`, then `data_ingest_plan` with the connection (host `scaleway`).

## Not yet

- A tenant that drops or changes a connection's project keeps earlier compute pins its claims no
  longer cover; its Data Worker plan is refused until the earlier registry is cleared.
- The Cloudflare Container host, backup, email and the Secrets capability. Backblaze in a
  Container on the tenant's own Data Worker is
  [shared-tenant-backblaze.md](shared-tenant-backblaze.md); its Container does not open
  `host: "cloudflare"` to a Scaleway connection.
