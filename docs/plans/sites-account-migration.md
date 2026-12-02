# Sites account migration

The first two phases keep the source instance, OAuth link, deployment, and
hostnames active. A stage uses an approved source's published Site and a
separate approved destination account. Its bucket and Worker names must be
unused in the Cloudflare account and in Pigeon's ownership inventory.

Use `site_migration_plan` with `source`, `destination`, `bucket`, and `worker`.
The preview reads the source release inventory and checks destination names.
Add `propose: true` to request approval of that exact stage. The approving
Pigeon administrator uses their own destination OAuth link. Their grant
must allow Cloudflare to confirm membership as an administrator in the
destination account, using the optional **Memberships Read** permission.

Approve the stage in the source instance's Inbox. The stage verifies both
approved record versions, both OAuth link generations, the source release
inventory, the prospective runtime, and the destination inventory revision.
The Directory reserves the names before any provider write. When staging
into an incumbent's account for the first time, its existing receipt-backed
resources become the account inventory's incumbent claims. For an incumbent
with an existing ingest Container, the stage verifies the approved account
registry pin, deployed Data Worker binding and revision, SQLite namespace,
and the Container application that serves it. The existing runtime can
continue serving jobs. A Data Worker upload that could recreate the runtime
requires a separate plan. The staged names
belong to the source instance. Its active record still points to its original
account.

A stage creates a new private R2 bucket, copies and verifies the reviewed
release history and its referenced blobs. Legacy Git-commit manifests without
release provenance and their unreferenced blobs stay in the source account.
Staging tests an alternate release
and restores the reviewed active pointer in the destination only. It uploads
a Worker with the new bucket binding and preview routes disabled. The
approving administrator can open the expiring, console-authenticated preview
to test the HTML and visual assets. Its sandbox disables scripts and forms.
That preview serves the verified R2 release through Core. The source deployment and
source release pointer stay active. If a stage is interrupted, its reserved
names require reconciliation before reuse. Cloudflare administrators should
avoid concurrent dashboard changes to the reserved names.

Moving the instance itself (its record and OAuth link), its zone, DNS, mail
and Data store into the destination is described in
[Instance account move](instance-account-move.md): it adopts a completed
stage, and each step needs the owner's passkey. Source resource cleanup still
requires a subsequent decision. The blog stage carries release assets and
history.

## Keeping an incumbent in place

For a dedicated linked account that will keep its existing site and host
placement, open **Cloudflare link → Review shared Sites conversion** in the
incumbent's overview. The review requires the Pigeon administrator who owns
the exact OAuth link and whose Cloudflare grant confirms administrator
membership. It checks the approved record and ledger against the live Worker,
R2 buckets, custom domains, provider zones, routes, and Email Routing.

The passkey covers those exact versions and observations. Pigeon verifies
them again and reserves the incumbent's existing footprint in the account
inventory. Pigeon sends only read requests for Cloudflare resources. The approved instance record
and link stay in place, and the review becomes stale if a checked resource
changes before approval. The resulting inventory records the evidence digest
and the reviewed ledger and link versions.

After conversion, admit each new instance separately with the normal Shared
Sites admission. New tenants use distinct resources and cannot attach domains
in the incumbent's zones. A later cross-account preview can still read the
incumbent's existing release and stage it in a separate destination account.


Later incumbent edits require two distinct owner approvals. Approve the
record, then open **Review incumbent changes** in the Cloudflare link panel
and approve the updated ownership evidence. The Directory advances the
reviewed record version and account inventory revision together. Existing
claims are retained. After re-review, plan and approve any provider writes
through the usual apply flow. See [Maintaining a converted incumbent](shared-sites-accounts.md#maintaining-a-converted-incumbent)
for the operations the incumbent can plan.
