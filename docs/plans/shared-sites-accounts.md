# Shared Cloudflare accounts for Sites

Shared Sites starts with new linked instances. Each instance has its own
Cloudflare OAuth link, Worker, private release buckets, and public hostnames.
An instance record opts in with `"shared_sites": true` and its exact
`account.account_id`. Dedicated links keep the default behavior.

In **Overview → Cloudflare link**, link the new tenant to its declared
account. The administrator performing admission must have a Pigeon admin
passkey and use their own Cloudflare link with **Memberships Read**. Review
**Shared Sites admission** in the Cloudflare link panel. Pigeon checks the
actor's accepted administrator membership in that exact account before
admitting the instance. OAuth consent for that optional scope requires a
linked OAuth client that offers it.

Plan and approve each Sites instance separately. The approval pins the
instance record version, OAuth link generation, account inventory revision,
and exact resource identities. The Directory reserves those resources before
the first provider write. Existing unowned resources are conflicts. A new
custom domain never overrides an existing origin or DNS record. Later plans
also verify its Cloudflare attachment ID. Worker and R2 operations use the
exact names addressed by the Cloudflare APIs. Avoid concurrent Cloudflare
dashboard edits to those names during an apply.

Publishing and rollback require the selected site's bucket claim and a
successful provisioning receipt. Each shared link remains independent.
Unlink preserves sibling grants and all inventory claims. Data, Jobs,
Secrets, and shared OAuth grants are outside this first rollout. A tenant is
retired by its own exact plan (below).
A provider write that completes without recording a receipt needs
reconciliation before a later apply can adopt the name.

This is a Pigeon ownership boundary for Sites operations. Cloudflare grants
and external Cloudflare administrators have their own permissions. The first
live setup requires explicit approval for the new records, admissions, and
their instance plans.

## Maintaining a converted incumbent

A dedicated instance can keep its Cloudflare resources when the account
becomes shared. Conversion records which resources and zones it already owns.
See [Keeping an incumbent in place](sites-account-migration.md#keeping-an-incumbent-in-place)
for the conversion review.

Approve an incumbent record edit with the usual owner passkey, then
approve **Review incumbent changes** in the Cloudflare link panel. Until
re-review succeeds, the new version cannot plan or apply. Re-review
checks the record and link, the shared account inventory, and live
Cloudflare evidence. If the evidence changes after review, open a fresh
review. The linked account and tenancy stay fixed through this workflow.

An incumbent can plan additions to its own footprint. The Directory
reserves the proposed claims before an approved apply writes to Cloudflare.
Existing unowned resources and sibling-owned resources are conflicts.
Hostnames must be in reviewed incumbent zones, and new zones require
re-review. The Data Worker can redeploy with its approved, digest-pinned
runner and its own Container application. A Data store may carry a name of
its own (`data.store` with `data.store_override`); the names made from it
are reserved like any other, and a name a sibling or the incumbent holds is
refused at proposal with its owner named. See
[Data-only tenants](shared-data-tenants.md#the-stores-name). To add a Jobs audit bucket,
save the instance’s default bucket in the record, complete re-review,
and approve the instance plan that creates the private bucket.

## Retiring a tenant

`instance_retire_plan {instance, keep_link?}` and `instance_retire_apply
{plan}` take a separate path for a record with `"shared_sites": true`
(`instances/tenancy/retiring.rs`). The dedicated path is unchanged, and an
instance in a shared account that is not a tenant (the converted incumbent, or
a resident) is still refused: retiring it is a separate flow.

The inventory is the tenancy group's claims owned by the tenant and pigeon's
receipts in its ledger (`ledger:{id}`), never a name pattern. A provider
resource is removed only when its claim is the tenant's and a receipt says
pigeon made it: Workers, site and Data buckets, the Jobs audit bucket, D1
(main and catalog), queues, the Container application, custom domains (by
their recorded attachment id), Secrets Store secrets pigeon wrote (the B2 slot
included) and minted API tokens. Every step names that claim and receipt.

The plan stops, and asks nothing, when:

- a resource is claimed by, bound to or served for another instance (a sibling
  or the incumbent);
- a reserved name has a provider resource but no receipt (reconcile it first);
- an ingest run, publishing job, mail import or shared account apply for the
  tenant has not finished;
- receipts list provider resources and the tenant has no link to remove them
  with. An empty tenant needs no link.

The order mirrors the dedicated path: stop serving (custom domains,
workers.dev), Workers, queues and Container applications, buckets (emptied
first), D1, then secrets and tokens, all through the tenant's own link. Then
pigeon's state: the tenant's reservations, admission, receipts and zone
ownership leave the group through its revision check (a concurrent sibling
write makes this step fail cleanly; plan again), then its per-instance keys
(the ledger, publishing queue rows, `ingest:runs:{id}`, `data_url:{id}`,
`data_key:{id}`), its site users, its link, and last its record and its place
in `instances:index`. The link is forgotten and its own grant revoked, unless
`keep_link`; when a sibling's link in the account was made by the same person
(or by someone unrecorded) the grant is kept, since it may be theirs too. A
grant Cloudflare no longer honours is not an error.

Kept and listed: anything without a receipt, every zone (only the tenant's
ownership entry goes), the account's Secrets Store and the account itself.

The provider is read, and the link refreshed, only when the tenant's
inventory names a provider resource. A tenant that was admitted and never
built plans to four steps: drop its reservations and admission, remove its
per-instance keys, revoke its link, delete its record. It applies with an
expired access token.

The approval is a `linked_plan` marked `retire`, passkey only, bound to the
digest of the steps, the account, the record version and the group revision.
`instance_retire_apply` plans again and refuses if any of them changed. Its
journal (`retire:{approval}`) resumes at the step that failed.

Runbook, retire an empty tenant: `instance_retire_plan {instance}`, approve,
`instance_retire_apply {plan}` until `complete`.
