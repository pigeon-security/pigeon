# Instance account move

Status: built on `claude/instance-account-move` (2026-12-02); nothing run. The move and every
zone-move step wait for the owner's passkey and are never delegated.

This continues [the Sites account migration](sites-account-migration.md). A completed stage
copied an instance's published site into a second linked account, which has its own
incumbent. Here the instance itself moves there: its record and OAuth link, then its zone, its
mail and its Data store. The source account's resources stay in place until a separate cleanup.

Placeholders below: the moving instance `home-a` in account A
(`00000000000000000000000000000001`), with Sites tenant `tenant-a`; account B
(`00000000000000000000000000000002`) with incumbent `incumbent-a`; zone `example.test`.

## What moves

This version moves a dedicated instance with this footprint:

- one public site with its own Worker and custom domains (redirects allowed);
- a Data store run inline in that Worker (its bucket and D1) and its mail.

`instance_account_move_plan` refuses anything else with the reason:

- a Shared Sites tenant;
- the platform instance;
- a platform subdomain, protected site, path mount or site mount;
- a Data store in its own Worker;
- backup or mail import;
- ingest runtimes or keys;
- a minted publisher;
- Secrets Store slots;
- a Jobs audit bucket;
- a capability Worker.

## Part 1: the account move

`instance_account_move_plan {instance, destination, stage, propose?}`

- `destination` is account B's incumbent. Its link, owned by the approving owner, names B.
- `stage` is the applied `site_migration_stage` approval for this instance's site in B.

The plan checks:

- The person is an administrator and an owner of the instance.
- The instance's link names A. The destination link is the person's and names B.
- No unlink or dedicated write is running in either account.
- The stage receipt proves `home-a`'s site was staged into B. The staged bucket is private, its
  live pointer is still the stage's release, and the staged Worker exists. These are read live
  through the owner's destination link.
- A's inventory still proves `home-a` is the current incumbent.
- Every resource in A's ledger has a later step (`fates`). A queue, Jobs bucket, Secrets Store,
  minted token, other bucket or other Worker refuses the move ("no planned step").
- B can admit `home-a`. Its claims there are exactly the staged Worker and bucket. None of its
  derived names (the Data bucket and D1) is claimed by another owner. Its zones overlap no zone
  reserved to B's incumbent or another resident, and no other owner's custom domain.

With `propose`, it asks for approval kind `account_move`. Approval is by the owner's passkey
only and is never delegated (`NEVER_KINDS`). The approval pins:

- both record versions;
- the link digest and the destination link's generation;
- both inventory revisions;
- the stage receipt's digest;
- the moved record;
- the fates.

`instance_account_move_apply {plan}` reviews everything again and then takes the approval. The
Directory (`cf.tenancy.move`) checks each pinned identity against what it stores now, then
writes all of this in one call:

- **A's inventory.** `home-a` leaves as the incumbent and is kept as *departed*. Its claims and
  its zone names stay reserved, so `tenant-a` can neither take its names nor reserve mail in
  its zone. Tenants' memberships and claims are unchanged, and A has no incumbent.
- **B's inventory.** `home-a` becomes a *resident* beside `incumbent-a`.
  - It adopts the staged Worker and bucket, with an adoption stamp bound to the stage receipt.
  - The Data bucket and D1 names its record derives are reserved for it now.
  - Its zones are *arriving* until a re-review sees them active in B.
- **The record.** It names B and moves one version on. It is served by the staged Worker from
  the staged bucket, with no jurisdiction.
- **The ledger.** A's ledger is archived (`ledger-moved:{instance}:{account}`). A new ledger
  lists the staged Worker with the digest `staged-preview`, so the first apply replaces it with
  the full Worker, and the staged bucket.
- **The link.** The link to A is kept only for reading A: the zone snapshot, the data copy and
  the later cleanup. The instance's own link is cleared, and the owner links B through the
  normal OAuth flow. That link is accepted because `home-a` is now B's resident.

A resident is planned like an incumbent. It plans only after its re-review, and only within its
own claims. Its mail steps stay in its own zone and Worker:

- Email Routing in its reviewed zone;
- a catch-all or rule to its own mail Worker;
- stale DNS removed in its zone;
- its configured destinations.

## Part 2: the zone move

`zone_move_plan {instance, step?, propose?}` reads, and writes only the snapshot.

- While the zone is active in A, each call snapshots it into the Directory
  (`zone-move:{instance}`): DNS records, rulesets, the main zone settings, Email Routing
  (status, catch-all, rules) and A's forward destinations.
- It answers the ordered checklist below with live status.
- With `step` (`copy` or `recreate`) it previews that write. With `propose` it asks for the
  owner's passkey, with kind `account_move`, for that step.

`zone_move_apply {plan}` runs one approved step once. It holds B's inventory with
`cf.tenancy.resident_write`, which allows only names reserved for the resident, and ends with
`cf.tenancy.finish`.

- **copy** (the owner's passkey):
  - Creates the Data bucket and D1 in B when they are missing, under names reserved at
    admission, and records them in the resident's ledger.
  - Copies R2 objects whose keys are missing, then checks every object's sha256 in B.
  - Copies D1 tables (`CREATE … IF NOT EXISTS`), then rows with `INSERT OR IGNORE`, then
    indexes. It then checks that every source row is held exactly in B.
  - Refuses triggers, views, virtual and WITHOUT ROWID tables, and nested values.
  - Never overwrites anything.
  - Adds the record's forward destinations in B, so Cloudflare sends the verification emails
    early.
  - Is bounded to 200 objects, 32 MiB per object and 20,000 rows. Running it again copies only
    what is new.
- **recreate** (the owner's passkey). Once the zone is active in B and re-reviewed, it creates
  the snapshot's portable DNS records that B lacks. Portable means the records that are not:
  - managed by Cloudflare;
  - NS or SOA;
  - the address of a custom-domain hostname;
  - Email Routing's MX, SPF or DKIM.

  It never overwrites. A name already held by a different record is left for the owner and
  listed.

Email Routing, its catch-all and rules, the custom domains and the full Worker come from the
instance's own `instance_plan` and `instance_apply` in B, using the resident's permits.

Zone settings and rulesets are snapshotted and shown in the plan for the owner to compare. They
are not recreated (see open decisions).

## The owner's sequence

1. **Stage the site in B.** Use `site_migration_plan` with `propose`, approve with a passkey,
   and the stage applies. This is already built.
2. **Move the instance.** Call `instance_account_move_plan` with `propose`, approve with a
   passkey, and then `instance_account_move_apply` runs.
3. **Link B.** In `home-a`'s Cloudflare link panel, choose Link and pick account B at
   Cloudflare.
4. **Review incumbent changes in B.** Approve with a passkey. The zone is still in A, so it
   stays *arriving*.
5. **Snapshot.** `zone_move_plan` takes it while the zone is still in A.
6. **Copy.** Call `zone_move_plan {step: "copy", propose: true}`, approve with a passkey, and
   `zone_move_apply` runs.
7. **Verify the forward destinations.** Open the link Cloudflare emails to each forward
   destination for account B. This happens in the mailbox.
8. **Move the domain.** These steps are in the Cloudflare dashboard:
   - Add `example.test` as a site in B.
   - Turn off DNSSEC in A.
   - In A, open Registrar, then Manage Domain, then Configuration, and move the domain to B's
     account id.
   - In B, accept it under Manage Domains and View Actions. The request expires after 5 days.

   Cloudflare's prerequisites: the domain was registered more than 10 days ago and is not
   locked. The domain is then locked for 30 days. Cloudflare moves no configuration: DNS, SSL,
   settings and Email Routing in B start empty. The zone in A becomes "Moved Away".
9. **Review incumbent changes in B again.** Approve with a passkey. The zone is now active in B
   and recorded.
10. **Recreate DNS.** Call `zone_move_plan {step: "recreate", propose: true}` and approve with a
    passkey.
11. **Apply the instance.** Call `instance_plan`, approve with a passkey, and `instance_apply`
    runs. It:
    - uploads the full Worker (site, inline Data store, mail handler), replacing the staged
      preview;
    - creates the Data bucket and D1 if the copy did not;
    - attaches the custom domains;
    - turns on Email Routing with its catch-all.
12. **Final copy.** Run step 6 again to pick up mail that reached A after the first copy.
13. **Verify.** `zone_move_plan` should show every item done:
    - the live release is unchanged;
    - the custom domains are on the moved Worker;
    - Email Routing and the catch-all go to it;
    - the destinations are verified.
14. **Clean up A later.** A separate step, not built (see open decisions).

## Downtime

- **The site.** It stops answering when Cloudflare moves the zone (step 8) and answers again
  once step 11 attaches the custom domains in B. Do steps 9 to 11 straight after the zone turns
  active. Expect minutes, plus resolvers caching the old records for up to their TTL.
- **Mail.** Senders retry while Email Routing is off. Mail that arrived in A between the copy
  and the cutover comes across in the final copy (step 12).

## Open decisions

- Other sites, own-Worker Data stores, backups, mail import, ingest, keys and Jobs audit buckets
  are refused for now. Each needs its own carry-over.
- The jurisdiction of the moved site bucket: the stage bucket has none, so an EU-only bucket
  becomes jurisdiction-free.
- The source cleanup: removing A's Worker, buckets and D1, and dropping the departed footprint
  from A's inventory. It is not built and needs its own approval.
- Revoking the old link: the grant kept for A stays valid until the cleanup, or until the owner
  revokes it at Cloudflare.
- Zone settings and rulesets are kept for comparison only. Recreating them needs a decision on
  which ones are portable.
- The order of B's applies: the downtime window depends on the owner approving step 11 promptly
  after the Registrar move.
- Pending approvals for A's tenants go stale, because A's inventory revision moves forward with
  the move. Each tenant plans again.
