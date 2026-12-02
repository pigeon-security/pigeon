# Shared account incumbent maintenance

A converted incumbent keeps its original claims and can change its record,
redeploy its Data Worker, and reserve additional resources in the shared
account. The linked account and tenancy are changed through separate workflows.

## Record approval and re-review

Use a separate owner passkey approval for re-review. Record approval saves
the new intent. Re-review binds that intent to the instance, record version,
link, account inventory revision, ledger, and live ownership evidence. A
saved version waits for re-review before it can plan or apply. Stale evidence
requires a fresh review. The Directory advances the reviewed record version
and inventory revision together, invalidating earlier plan approvals.

Keep existing claims and the conversion's applied ownership evidence.
Re-review may authorize a new runner pin and additional zones after checking
ownership. Provider creation happens only on a later approved apply.

## Data Worker redeploys

Reuse the tenant runtime validation. The approved record pins a full Git
revision and a digest in the linked account's registry. Pigeon checks that
the Container application belongs to this Data Worker and that the
application serves its Durable Object namespace. Revalidate this relationship
when applying. A runner change starts with a record edit and re-review.

## New claims

Derive prospective claims from the reviewed record and reserve them before
the first provider write. Check incumbent and sibling ownership in both
directions. Use approved incumbent zones for hostnames, and require exact
provider ownership when recording a domain a Pigeon-managed Worker already
serves. Conversion evidence for one resource does not authorize writes to a
new resource or to a grandfathered Jobs audit bucket. A separate plan step
creates the instance’s default audit bucket. Audit exports to that destination
wait for a provisioning receipt.

Preserve the original maintenance operations for publisher rotation, legacy
catalog cleanup, backups, and mail configuration. Exercise ownership
conflicts, drift, and legacy records through the smoke suite alongside the
tenant and dedicated account cases.

## Rollout

Land the record, runtime, and ownership changes together. Check the existing
`noisypigeon` plan first. Settle any pending `willowgraysen` plan and have the
owner approve Shared Sites conversion. Replan after conversion to verify the
existing B2 runtime can accompany a Data Worker upload. Check that both ingest
and catalog replay are idle before any approved `willowgraysen` apply.
