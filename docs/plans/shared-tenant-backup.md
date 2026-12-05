# Data backup for shared account tenants

Status: built. Extends [shared-data-tenants.md](shared-data-tenants.md),
[shared-tenant-ingest.md](shared-tenant-ingest.md) and the protected backup of
[backblaze-backup.md](backblaze-backup.md).

## Goal

A tenant of a shared Cloudflare account (`shared_sites: true`) can turn on the existing R2 to
Backblaze B2 protected backup for its own `{instance}-data`. Its backup uses only its own
resources: its own queues, its own Data Worker as their only producer and consumer, its own
Secrets Store slot for the B2 key and its own private Jobs audit bucket. It never creates,
binds, consumes or adopts another instance's queue, slot or bucket, and the incumbent's steps are
unchanged.

## Decisions

1. **Record rules.** `tenancy::profile_problem` now admits `data.backup` on a tenant's
   `own_worker` Data store when the record also has Jobs with its own default audit bucket
   (`{instance}-jobs-audit`, or `{store}-audit` for a store with its own name; already claimed as in [shared-tenant-ingest.md](shared-tenant-ingest.md)
   decision 4): the backup's terminal receipts go there (`data_store::backup_audit_bucket`), and
   the plan verifies the bucket is private before it binds it, as for any linked backup. Still
   refused: a hand-made multipart publisher, external read, whole-zone mail, historical mail
   import and the `secrets` capability.
2. **The queues are claimed.** Queue names are unique in an account, so a tenant whose record
   has a backup claims `Kind::Queue` `pigeon_ingest::datastore::backup_queue("{instance}-data")`
   (`{instance}-data-backup`) and `backup_dlq` (`{instance}-data-backup-dlq`), owned by the
   tenant (`tenancy::tenant_backup_queues`, in `tenancy::resources`). The first approved apply
   reserves them; a name a sibling or the incumbent holds is refused at the reservation.
3. **Existing queues are never adopted.** The Data plan already marks a queue that exists but
   is not in the instance's ledger as a conflict, and a backup queue that another Worker
   consumes as a conflict. Nothing new was needed there.
4. **The key slot is claimed.** The B2 key lives in `DATA_B2_{STORE}` (for `tenant-a`,
   `DATA_B2_TENANT_A_DATA`), derived from the instance's own store name, or in `{STORE}_B2_KEY`
   when the record sets the store's name with `store_override` (`SPACE_TENANT_A_DATA_B2_KEY`
   for `space-tenant-a-data`, [linked-data.md](linked-data.md#the-stores-name)). It is claimed as its
   `Kind::Secret` in the account's one Secrets Store (`tenancy::tenant_backup_slot`, in
   `linked_secret_resources`). `Group::permits_secret` therefore lets only that tenant write or
   bind it. The incumbent's backup slot is unchanged and unclaimed, as before.
5. **Plan steps** (`tenancy::permit_step`). A tenant may create only its own two queues (the
   dead-letter queue bare, the backup queue bare or consumed by its own Data Worker into its own
   dead-letter queue), set only its own Data Worker as the backup queue's consumer with its own
   dead-letter queue, add the notification only from its own Data bucket to its own backup
   queue, queue the inventory only on its own backup queue, and upload its Data Worker with a
   `backup` only when its proof holds both queues and the key slot. `permit_tenant_step` also
   requires the upload's backup bucket and the inventory generation to be exactly those of the
   approved record, and `step_slots` checks the bound key slot with `permits_secret`.
   `permit_incumbent_step` is unchanged.
6. **The key write.** A new console write, `data-backup-key-set` (a credential card: an agent
   proposes it with `card_propose`, the person pastes `KEY_ID:APPLICATION_KEY` on the card),
   checks the key with Backblaze's own `b2_authorize_account`: the approved endpoint, and
   exactly the scope the Data Worker requires (`pigeon_ingest::datastore::backup_key_scope`:
   the approved bucket alone; no deletion, retention change or governance bypass). It then
   checks the slot with `tenancy::require_secret` and stores the key through
   `tenancy::secret_write::put`, like the staged ingest source keys. A dedicated linked instance
   may use the same write for its own store; the incumbent of a shared account keeps setting
   its key as before.
7. **The Data Worker is unchanged.** Before every copy it still checks the key's bucket
   restriction and capabilities, the bucket's privacy and its default Governance retention, and
   each copied object's lock. Its bindings (`BACKUP`, `B2_KEYS`, `BACKUP_QUEUE`,
   `BACKUP_GENERATION`, `JOBS_AUDIT`) are all named for the instance by the upload.

No D1 migration, no Data Worker change and no policy or CI change.

## Steps for a tenant

1. In Backblaze (an account independent of the ingest source), make the backup bucket
   (`example-backup-bucket`), private, with **Object Lock** on and a default retention in
   **Governance** mode (the owner chooses the period), and a lifecycle rule that cancels stale
   unfinished multipart uploads.
2. Make an application key restricted to that bucket with exactly `listBuckets`, `listFiles`,
   `readBuckets`, `readFiles`, `writeFiles`, `readBucketRetentions` and `readFileRetentions`.
3. Re-link the tenant if its link lacks **Queues Write** or **Secrets Store Write** (beside
   **D1 Write** and the scopes it already needs). Admission is not reviewed again.
4. Set up Jobs from the instance's Capabilities console if it has none: it reserves and creates
   `{instance}-jobs-audit` (`{store}-audit` for a store with a name of its own).
5. Propose the record change (owner approves), keeping every other field:

   ```json
   "data": { "placement": "own_worker",
     "backup": { "bucket": "example-backup-bucket",
                 "endpoint": "https://s3.<region>.backblazeb2.com", "region": "<region>" } }
   ```

6. Propose `data-backup-key-set` for the instance (`card_propose`); the person pastes the key
   on the card and approves it. It is checked and stored in `DATA_B2_{STORE}` (`{STORE}_B2_KEY`
   with `store_override`).
7. `instance_plan`, review (the two queue claims and the key slot, the queues, the Data Worker
   upload with `backup`, the consumer, the bucket notification and the inventory), approve and
   apply.
8. Follow `data_backup_status {"instance": "tenant-a"}` for the inventory, the queues' backlog
   and the receipts, and test a restore before relying on it.

## Rescan, a named consumer and progress

A tenant's backup takes the rescan, the named-consumer stop and `data_backup_status` of
[backblaze-backup.md](backblaze-backup.md#rescan) as any linked backup does:

- `instance_plan {"instance": "tenant-a", "data_backup_rescan": true}` uploads the tenant's own
  Data Worker binding a new inventory generation, then queues its kickoff on its own backup
  queue. `permit_tenant_step` accepts the kickoff only when its generation is exactly the
  approved record's for its rescan (`data_plan::backup_generation_at`), so a crafted generation,
  or one with another rescan number, is refused.
- A backup queue read by another Worker or an HTTP pull consumer stops the plan naming them;
  the owner removes them in the provider dashboard. pigeon removes none.
- `data_backup_status` reads the tenant's queues, consumers, key slot and its own Jobs audit
  bucket with the tenant's own link, never another instance's or a home credential.

To finish a stalled backup: `instance_plan {instance, data_backup_rescan: true}`, approve,
apply; follow `data_backup_status`.

## Dehydrating a tenant's store

A tenant's store dehydrates as a dedicated instance's does
([data-dehydrate.md](data-dehydrate.md)): the freeze is its own Data Worker's redeploy, the
verify job runs on its own backup queue against its own B2 bucket, and the report goes to its
own Jobs audit bucket, read with the tenant's own link. Retiring a tenant with a backup keeps
its B2 key's slot (it is no longer deleted with the tenant's other secrets), and deletes its
Data objects only with a verified copy or `discard_data`.

## Not yet

- A tenant that drops its backup keeps its queues, claims and slot (claims are never
  released); removing them is not planned. Switching the backup off and on again with the same
  bucket keeps the same inventory generation, so objects written while it was off are not
  copied until a rescan (`data_backup_rescan`) catches it up.
- A tenant whose account has no Secrets Store yet must let a plan create it (for example with
  the minted publisher) before the backup plan; the backup plan alone does not create one.
