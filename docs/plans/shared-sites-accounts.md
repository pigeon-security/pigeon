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
Unlink preserves sibling grants and all inventory claims. Shared retirement,
Data, Jobs, Secrets, and shared OAuth grants are outside this first rollout.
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
