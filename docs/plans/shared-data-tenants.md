# Data-only tenants in a shared Cloudflare account

Status: built (first step). Extends [shared-sites-accounts.md](shared-sites-accounts.md).

## Goal

A shared account (one converted with **Review shared Sites conversion**, or one that admitted
Sites tenants) can also hold an instance that has no site and no instance Worker: only its Data
store, in its own Worker, plus MCP Federation with the home instance. An instance with nothing
yet (no Worker, no sites, no Data) is admissible too, so it can be linked and admitted before
anything is planned.

## Rules

`tenancy::profile_problem` accepts a `shared_sites` record when:

- its capabilities are only `data` and `mcp-federation` (and, since
  [shared-tenant-ingest.md](shared-tenant-ingest.md), `jobs`, `cloud`, `digitalocean` and
  `data-ingest`);
- it names a Worker and at least one site, or neither (then no redirects either);
- its Data store, if any, runs in its own Worker (`{instance}-data`), with no hand-made
  multipart publisher, external read, or unapproved ingest Container runtime
  (the minted publisher, DigitalOcean ingest and Jobs are
  [shared-tenant-ingest.md](shared-tenant-ingest.md); the B2 backup, on its own queues and key
  slot, is [shared-tenant-backup.md](shared-tenant-backup.md)).

`tenancy::resources` reserves the store's Worker, R2 bucket and D1 database, all named
`{instance}-data`, beside any Sites resources. `tenancy::permit_step` lets a tenant's plan
create that bucket and database, run its migrations, turn on its Worker's workers.dev address and
upload its data Worker bound only to its reserved bucket and database, with no backup, mail
import, ingest runtime, publisher or compute registry. Everything else stays refused, as before.

Existing names are never adopted: the data plan already marks a bucket, database or Worker that
pigeon did not create as a conflict, and the account reservation refuses a name a sibling owns.

## Mail on a tenant hostname

A tenant may add `data.email` to its existing `own_worker` Data store. The hostname must be
strictly below a listed zone in the linked account, outside `pigeon.dev` and outside zones
reserved to the incumbent. The first approved apply reserves the hostname as a `Domain`, just
like a Sites or redirect hostname. Listing the parent zone does not reserve it. Siblings can
use different hostnames in the same unreserved zone. A site and an instance Worker are not
required.

For `tenant-a` **edit record v7**, keeping the other fields (especially `data.placement`,
`multipart_mint` and the ingest connections). Set `zones` to `["example.test"]` and add this
object at `data.email`, substituting the person's real forwarding address:

```json
{
  "domain": "tenant-a.example.test",
  "addresses": [{ "local": "backblaze" }],
  "forward": { "scope": "listed", "to": "person@example.com" }
}
```

Only `backblaze@tenant-a.example.test` gets a rule, to `tenant-a-data`. There is no tenant
catch-all. The plan waits until Cloudflare's MX and SPF are on `tenant-a.example.test`;
Cloudflare puts no DKIM key on a routed subdomain, so its apex key
`cf2024-1._domainkey.example.test` counts for it. See [Email: shared tenant subdomains](email.md#shared-tenant-subdomains) for the
link grants and Cloudflare onboarding steps.

An admitted tenant can also receive mail on a zone it owns. The owner must
approve the zone reservation before configuring apex mail. See
[Tenant zone ownership](tenant-zone-ownership.md) for the review and setup.

## Not yet

Jobs, DigitalOcean ingest and the minted multipart publisher are built in
[shared-tenant-ingest.md](shared-tenant-ingest.md). Still refused for a tenant:

- **Scaleway on a Container.** Scaleway on a Scaleway Instance is
  [shared-tenant-scaleway.md](shared-tenant-scaleway.md); Backblaze in a Container on the
  tenant's own Data Worker is [shared-tenant-backblaze.md](shared-tenant-backblaze.md).
- Historical mail import for shared tenants, external read, a hand-made multipart
  publisher and the general Secrets capability.

The B2 backup, on the tenant's own queues, key slot and Jobs audit bucket, is built in
[shared-tenant-backup.md](shared-tenant-backup.md).

## Steps for a tenant

1. Propose the record (`shared_sites: true`, the account's exact ID), and the home instance's
   federation grant if wanted. The owner approves each.
2. Link the tenant to the account, then review **Shared Sites admission** (Memberships Read).
3. Plan and approve; the apply reserves the names, then creates them.
