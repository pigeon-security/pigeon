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
