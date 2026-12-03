# Jobs and DigitalOcean ingest for shared account tenants

Status: built. Extends [shared-data-tenants.md](shared-data-tenants.md) and
[shared-sites-accounts.md](shared-sites-accounts.md).

## Goal

A tenant of a shared Cloudflare account (`shared_sites: true`) can run **Jobs** and
**DigitalOcean data ingest** into its own `{instance}-data`: Droplet compute brokered by its Data
Worker, a Spaces source key staged in the account's Secrets Store, and a minted multipart
publisher for large files. Each tenant's connection is independent, even in the same DigitalOcean
team as another instance: its own record fields, compute slots and generations, source slots,
publisher token, audit bucket and approvals. No tenant reads, binds, overwrites, rotates or
deletes another instance's secrets, token or buckets, and the incumbent's footprint stays
reserved.

## Decisions

1. **The account's one Secrets Store is shared.** It is claimed as `Kind::SecretsStore`
   (`secrets-store`), owned by the account (`tenancy::SHARED`, `*account`, never an instance
   id). A tenant's reservation includes it whenever its record needs a slot
   (`tenancy::needs_store`). The first reviewed tenant apply that finds no store creates it
   (`CreateSecretsStore { name: "pigeon" }`) and records its id on the claim
   (`cf.tenancy.store`); after that, every tenant plan that would create one is refused, and
   every store a tenant step names must be the recorded one. No step deletes a store, and
   `permit_step` refuses every step it does not list. A store that already existed (made by the
   incumbent or by hand) is used, not recorded.
2. **Slots are claimed by namespace, derived from the instance id.** `tenancy::secret_resources`
   reserves, as the tenant's own:
   - `Kind::SecretPrefix` `DATA_R2_PUBLISH_<sha256(id)[..16]>_` (minted publisher,
     `data_publisher::slot_prefix`), with `data.multipart_mint`; `{STORE}_PUBLISH_` for a store
     with a name of its own ([linked-data.md](linked-data.md#the-stores-name));
   - `Kind::SecretPrefix` `DO_COMPUTE_<hmac(id:team)[..12]>_` (compute generations,
     `tenancy::compute_prefix`), with `cloud.digitalocean.team_id`;
   - `Kind::Secret` `INGEST_SRC_<sha256(id, account, connection, scope, generation)[..40]>` for
     each staged source (`data.ingest.source_generations`).

   Two names overlap when equal or when a namespace holds the other (`tenancy::overlaps`); the
   reservation and `instance.record_save` refuse any overlap with another instance's claim, or
   with the incumbent's publisher namespace, which its minted publisher implies. Since each name
   hashes the instance id, two instances in the same team never share one.
3. **No general Secrets capability for tenants.** `secrets` (Access › Secrets) stays off: it lists
   and sets arbitrary names, and the store's metadata is shared. Only the three namespaces above
   are written, each by its own flow, each checked by `Group::permits_secret`:
   DigitalOcean compute store and registration (`digitalocean_compute::{store, save,
   store_check}`, and `digitalocean.compute.activate` in the Directory), the staged Spaces source
   key (`connections::store_owned`), and, inside a reviewed plan, the publisher mint and slot
   removal. The tenant's link still needs the **Secrets Store Write** scope for these.
4. **Jobs audit bucket.** A tenant's `jobs.audit_bucket` must be its default,
   `jobs_audit::default_bucket(id)` (`{instance}-jobs-audit`; `{store}-audit` for a store with
   a name of its own, so set `data.store` before or with ingest), and is claimed as its
   `Kind::Bucket`. Jobs setup reserves it in the inventory (`cf.tenancy.jobs_audit`) before it
   creates it, reuses an existing bucket only when that claim is already the tenant's (an
   existing name is never adopted), and `instance.jobs_audit_save` saves the record only with the
   claim in place. The incumbent's Jobs configuration stays pinned, as before.
5. **Minted publisher token.** The token id is Cloudflare's, so it is recorded at mint time as
   `Kind::Token` owned by the tenant (`cf.tenancy.token`, bound to the active apply's token); a
   token that cannot be recorded is revoked at once. A tenant may mint only for its own Data
   bucket (the policy shape is still `data_mint::allowed_policy`, one bucket), put its credential
   only in its own publisher namespace, remove only its own publisher slots, set the lifecycle
   rule only on its own Data bucket, and revoke only a token it holds the claim for.
   `ledger.multipart_retired` stays per instance. The incumbent's maintenance steps are as
   before, except that it cannot revoke a token a tenant holds.
6. **The Data Worker upload** of a tenant may bind a `publisher` (this account, its own bucket,
   its own namespace) and a `digitalocean_compute` registry (this account, every pin's slot in its
   own compute namespace), and the staged source slots its record derives; every store named must
   be the recorded one. `backup`, `mail_import`, `mail_import_audit` and a Backblaze
   `ingest_runtime` (Containers) stay refused. A `scaleway_compute` registry is allowed on the
   same terms since [shared-tenant-scaleway.md](shared-tenant-scaleway.md), and a Backblaze
   `ingest_runtime` on its own Container application since
   [shared-tenant-backblaze.md](shared-tenant-backblaze.md).
7. **Record rules.** `tenancy::profile_problem` now admits, beside `data` and `mcp-federation`:
   `jobs` (its default audit bucket only), `cloud` and `digitalocean` (inline),
   `data-ingest` with `digitalocean` connections only and `source_generations` naming them, and
   `data.multipart_mint`. Still refused: email, zones, backup, mail import, external read, a
   hand-made publisher, Backblaze, the single-source Scaleway field, a Container runtime, the
   `secrets` capability and anything placed `own_worker` other than Data. Named Scaleway
   connections are admitted since [shared-tenant-scaleway.md](shared-tenant-scaleway.md), named
   Backblaze ones with a pinned runner since
   [shared-tenant-backblaze.md](shared-tenant-backblaze.md). The
   console offers the same options; a record outside these rules fails validation when
   proposed.
8. **Incumbent interplay.** `permit_incumbent_step` is unchanged. The incumbent's footprint holds
   no secret claims, but its publisher namespace is implied, so no tenant can claim into it; and
   an incumbent's out-of-plan slot writes are refused only where a tenant's claim covers the slot.
9. **Federation.** The DigitalOcean job tools (`digitalocean_droplet_status/jobs/job`) need only
   `digitalocean`, `jobs` and the federation grant; nothing there refuses a tenant.

No D1 migration and no Data Worker change: the Worker already binds slots by name.

## Steps for a tenant (such as `tenant-a`)

1. Re-link the tenant if its link lacks **Secrets Store Write**, **D1 Write** or, for the minted
   publisher, **Account API Tokens Write**. Admission is not reviewed again: membership stays,
   and the new claims are reserved by the next approved apply.
2. Propose the record change (owner approves):

   ```json
   "data": { "placement": "own_worker", "multipart_mint": true,
             "ingest": { "connections": { "<name>": { "provider": "digitalocean",
                 "region": "<region>", "bucket": "<source-bucket>", "prefix": "<prefix/>" } } } },
   "cloud": { "gateway": { "placement": "inline" },
              "digitalocean": { "team_id": "<team>", "droplet_health": true,
                                "spaces": { "region": "<region>", "bucket": "<source-bucket>" } } }
   ```

3. Set up Jobs from the instance's Capabilities console: it reserves and creates
   `{instance}-jobs-audit` and saves `"jobs": { "audit_bucket": "{instance}-jobs-audit" }`
   (`{store}-audit` for a store with a name of its own; set `data.store` before this step).
4. Save the DigitalOcean API token and the Spaces read key (sealed per instance, as before).
5. Plan and approve: the apply creates the account's Secrets Store if there is none, reserves the
   claims, sets the lifecycle rule and mints the publisher token (the next plan mints if the
   store was only just created).
6. **Use owning account** for the connection (sets `source_generations`), store the Spaces key in
   its slot, store and register the DigitalOcean compute key, then plan and approve again to bind
   the publisher, the source slot and the compute generation into `{instance}-data`.

## Not yet

- A store that predates every tenant apply is used without its id being recorded.
- A tenant that changes its DigitalOcean team keeps earlier compute pins its new claims do not
  cover; its plan is refused until the earlier registry is cleared.
- Scaleway on a Cloudflare Container, backup, email and the general Secrets capability for
  tenants. Scaleway on a Scaleway Instance is
  [shared-tenant-scaleway.md](shared-tenant-scaleway.md); Backblaze in a Container on the
  tenant's own Data Worker is [shared-tenant-backblaze.md](shared-tenant-backblaze.md).
