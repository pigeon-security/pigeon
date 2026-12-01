# Backblaze ingest for shared account tenants

Status: built. Extends [shared-tenant-ingest.md](shared-tenant-ingest.md) (DigitalOcean),
[shared-tenant-scaleway.md](shared-tenant-scaleway.md) (Scaleway Instance) and the dedicated
Backblaze path in [ingest.md](ingest.md) ("Backblaze on a linked instance").

## Goal

A tenant of a shared Cloudflare account (`shared_sites: true`) can run **Backblaze B2** data
ingest into its own `{instance}-data`, in a **Cloudflare Container** attached to its own Data
Worker, as an independent connection. It never creates, updates, adopts or deletes another
instance's Container application, never binds another's slot, and never writes the account's
container registry.

## Decisions

1. **The Container application is claimed.** Application names are unique in an account, so a
   tenant whose record pins a runner claims `Kind::ContainerApp`
   `data_ingest_runtime::application_name("{instance}-data")` (`{instance}-data-ingest`; a
   hashed name for a long Worker name), owned by the tenant (`tenancy::container_app`). The
   claim is reserved by the first approved apply, like every other name. The incumbent's applied
   Container (`Incumbent.runtime`, recorded at conversion) is an implied claim
   (`Group::implied`), so no tenant can claim its name.
2. **The Durable Object namespace is not claimed.** The `IngestJob` SQLite class and its
   namespace belong to the Worker script that declares it (`data_ingest_runtime::namespace`
   matches `script == {instance}-data`), and the migration tag is per script. The Worker is
   already the tenant's claim, so the namespace needs none of its own.
3. **Registry images are never claimed or written.** The registry is account-wide; pigeon has no
   push, retag or delete path for it (`pigeon_core::registry` reads only). A tenant only
   *references* an image: `runtime.image` must be
   `registry.cloudflare.com/<this account>/pigeon-ingest-runner@sha256:<64 hex>` with a full
   40-character `revision` (`Runtime::valid_for(account)`), so a tag, another repository or
   another account's registry is refused at the record and again at the step. A digest is
   immutable, so two tenants may reference the same one safely. The image is put in the
   registry by the account's owner (see *Image* below). Cloudflare's image preparation
   (`POST /containers/image-preparations`) is idempotent and read-only for the registry.
4. **Record rules.** `tenancy::profile_problem` admits `data.ingest.connections.<name>` with
   `provider: "backblaze"` when the connection pins its `runtime`, and the connection's
   `source_generations`. Data must be `own_worker`, and the record's Backblaze runners must be one
   image valid for the account (`data_ingest_runtime::record_problem`). Still refused: the
   single-source `data.ingest.backblaze` field (its `INGEST_B2_<INSTANCE>` slot is a hand-made
   Worker secret, not a derived claim), a Backblaze connection without a runner, the
   single-source Scaleway field, backup, email, mail import, the `secrets` capability.
   **Scaleway on a Cloudflare Container stays refused** (`scaleway_source::record_host`, now
   also inside `backblaze::plan`): it would fall out of the Backblaze Container, but its run
   grant path has not been reviewed for tenants, so a tenant's Scaleway connection still runs
   only on a Scaleway Instance.
5. **Plan steps.** The Container is created and updated only inside `UploadDataWorker` (image
   preparation, the `INGEST_JOB` binding and migration, then `attach`, which creates the
   application for the Worker's own namespace). `permit_step` lets a tenant's upload carry
   `ingest_runtime` only when the Worker is its own `{instance}-data`, the image is valid for
   the proof's account, and the proof holds the `ContainerApp` claim for that Worker.
   `permit_tenant_step` also requires the runtime to be exactly the one the approved record pins
   and the application to be held by no other instance. The incumbent's
   `permit_incumbent_step` is unchanged: it still never carries a runtime.
6. **Observed applications.** Before a tenant plan (and again at apply, which replans),
   `instances::planned` lists the account's Container applications by the tenant's application
   name (`data_ingest_runtime::named`, with the Containers scope) and
   `Group::verify_container_apps` refuses one unless the tenant holds the claim, pigeon uploaded
   its Data Worker (the ledger), and the application serves that Worker's own namespace. An
   existing application with that name and no claim is a conflict, never adopted.
7. **Out-of-plan writes.** The read key is stored with `connections::store_owned` in its
   `INGEST_SRC_` slot, checked by `tenancy::require_secret`, as for DigitalOcean and Scaleway.
   "Use owning account" is a record change (`source_generations`), checked at save against the
   inventory. Backblaze has no Directory registration or activation: the runner pin lives in the
   record.
8. **Runs.** `backblaze::tenant_custody` makes the tenant rule explicit in plan and start: a
   tenant runs a Container only for a named Backblaze connection whose key is in the owning
   account (so the start request carries no key, only the slot reference), writing through its
   managed destination. The platform-sealed key, the single-source field and a Scaleway source
   are refused. Nothing else in the run path assumes a dedicated account: the Data and Jobs
   audit buckets, the catalog D1, the publisher and the Data Worker are all named for the
   instance and checked against the linked account.

No D1 migration and no Data Worker or runner change.

## Image

The owner (or release automation with that account's credentials) puts the runner in the
account's registry; pigeon only pins it. For account `45017763d00a05ee9ff3aaaa15f05145`:

1. Pick the revision: the full commit of the runner wanted, normally the same one
   willowgraysen pins (`data.ingest.connections.<b2>.runtime.revision` in its record), so the
   runner and Data Worker features match.
2. From a checkout at that commit:

   ```sh
   REV=<40-hex commit>; SHORT=$(printf %.7s "$REV")
   docker build --platform linux/amd64 -f src/ingest-runner/Dockerfile \
     --build-arg PIGEON_COMMIT="$REV" -t "pigeon-ingest-runner:$SHORT" .
   CLOUDFLARE_ACCOUNT_ID=45017763d00a05ee9ff3aaaa15f05145 \
     npx wrangler@4.166.0 containers push "pigeon-ingest-runner:$SHORT"
   CLOUDFLARE_ACCOUNT_ID=45017763d00a05ee9ff3aaaa15f05145 \
     npx wrangler@4.166.0 containers images list
   ```

   with a Wrangler login (or API token) for that account holding Workers Containers Write.
3. Take the pushed linux/amd64 manifest digest from the push or the list:
   `registry.cloudflare.com/45017763d00a05ee9ff3aaaa15f05145/pigeon-ingest-runner@sha256:<digest>`.

Never delete or retag a digest a record pins. A tenant's plan refuses any other repository,
tag or account.

## Steps for a tenant (`dawnajones`)

1. Re-link `dawnajones` with **Workers Containers Write** beside **Secrets Store Write**,
   **D1 Write** and **Account API Tokens Write**.
2. Push the image and read its digest (*Image*).
3. Propose the record change (owner approves), beside the existing DigitalOcean connection:

   ```json
   "data": { "placement": "own_worker", "multipart_mint": true,
     "ingest": { "connections": { "custodial": {
       "provider": "backblaze", "name": "custodial", "region": "ca-east-006",
       "bucket": "custodial-1bnc2a-duck-jellyfish",
       "runtime": {
         "image": "registry.cloudflare.com/45017763d00a05ee9ff3aaaa15f05145/pigeon-ingest-runner@sha256:<digest>",
         "revision": "<40-hex commit>" } } } } }
   ```

4. **Use owning account** for `custodial` (sets `source_generations.custodial`; owner
   approves), then **Set** a B2 application key limited to the bucket with list and read only
   (`KEY_ID:APPLICATION_KEY`): it is checked and stored in its `INGEST_SRC_…` slot.
5. `instance_plan`, review (the `dawnajones-data-ingest` claim, the image preparation, the Data
   Worker upload with `ingest_runtime`), approve and apply. If Cloudflare is still preparing the
   image, plan and apply again once it is ready.
6. `data_ingest_multipart_check` for `dawnajones` (the largest object is about 4.2 GB).
7. `data_ingest_plan {"instance": "dawnajones", "connection": "custodial", "prefix": "<a small
   prefix>/"}` (a dry run by default), approve, `data_ingest_start`, `data_ingest_status`.
8. The full run: `data_ingest_plan` without the prefix, `dry_run: false`, `size_bytes` about
   739 GB, `objects` about 373,000 and `shards` (for example 8), approve and start; continue each
   shard that does not finish.

## Not yet

- Scaleway on a Cloudflare Container for tenants.
- Removing a tenant's Container: a tenant that drops its Backblaze connections keeps its
  application and claim (claims are never released), and removing the application or the
  Worker's ingest class is not planned; the owner removes them by hand.
