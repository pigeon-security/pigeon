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
- its Data store, if any, runs in its own Worker (`{instance}-data`), with no backup, hand-made
  multipart publisher, external read, email domain or addresses, or ingest Container runtime
  (the minted publisher, DigitalOcean ingest and Jobs are
  [shared-tenant-ingest.md](shared-tenant-ingest.md)).

`tenancy::resources` reserves the store's Worker, R2 bucket and D1 database, all named
`{instance}-data`, beside any Sites resources. `tenancy::permit_step` lets a tenant's plan
create that bucket and database, run its migrations, turn on its Worker's workers.dev address and
upload its data Worker bound only to its reserved bucket and database, with no backup, mail
import, ingest runtime, publisher or compute registry. Everything else stays refused, as before.

Existing names are never adopted: the data plan already marks a bucket, database or Worker that
pigeon did not create as a conflict, and the account reservation refuses a name a sibling owns.

## Not yet

Jobs, DigitalOcean ingest and the minted multipart publisher are built in
[shared-tenant-ingest.md](shared-tenant-ingest.md). Still refused for a tenant:

- **Scaleway on a Container.** Scaleway on a Scaleway Instance is
  [shared-tenant-scaleway.md](shared-tenant-scaleway.md); Backblaze in a Container on the
  tenant's own Data Worker is [shared-tenant-backblaze.md](shared-tenant-backblaze.md).
- **Backup** (queues and a B2 key slot), **email** (a zone's Email Routing), historical mail
  import, external read, a hand-made multipart publisher and the general Secrets capability.

## Steps for a tenant

1. Propose the record (`shared_sites: true`, the account's exact ID), and the home instance's
   federation grant if wanted. The owner approves each.
2. Link the tenant to the account, then review **Shared Sites admission** (Memberships Read).
3. Plan and approve; the apply reserves the names, then creates them.
