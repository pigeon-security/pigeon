# Tenant zone ownership

An admitted Shared Sites tenant can reserve a zone in its linked Cloudflare
account. The Directory stores the reservation alongside shared-account
inventory. Listing a zone in the record makes it eligible for review.

## Ownership review

`shared_sites_zone_review {instance, zone}` reads the tenant record, its link,
the live Cloudflare zone, and the account inventory. It verifies the actor's
accepted administrator membership in the account, the active zone's identity,
and any overlapping sibling claims. The `shared-sites-zone-own` passkey action
rechecks the pinned record version, link generation, inventory revision, and
zone identity before reserving the zone. A stale review requires a fresh one.

The reservation bars sibling instances from claiming hostnames in the zone.
The tenant still uses its own Data Worker and its existing Shared Sites
capabilities. A later mail apply checks the reservation before changing live
Cloudflare Email Routing.

## Set up apex mail

1. Link and admit the tenant to its exact Cloudflare account. Keep the Data
   Worker and Email Routing permissions, including the grant used to mint a
   rules credential scoped to the zone.
2. Add the zone to the approved instance record. In the Cloudflare account
   panel, open **Review zone ownership**, select the zone and approve the
   reviewed reservation with a passkey.
3. Approve the email record with `data.email.domain` set to the zone and
   `data.email.recipient_mailboxes` set to `true`. Add a `forward.to`
   destination and any mailbox names under `forward.skip`.
4. Review and approve the instance plan. Resolve any existing non-Cloudflare
   MX records, unmanaged catch-all, or enabled apex recipient rules before
   planning the mail cutover again. Verify the destination address with
   Cloudflare, then send a message to `user@example.test` and check the
   recipient mailbox and forwarding delivery.

Unlink retains the reservation. Releasing or transferring a tenant's zone
requires a future workflow that reconciles its routing and dependent claims.
Zone ownership does not grant historical mailbox import to a shared tenant.

## Releasing an incumbent's domain or mail zone

A dedicated instance, or a shared account's incumbent, gives up what it holds
and its record no longer names with its own plan:
`instance_plan {instance, release: ["example.test"]}`.

1. Change the record first: drop the site targets and redirects on the
   hostname, its `zones` entry, and `data.email` (or its domain) for the zone.
   The planner refuses a name the record still uses, a name the instance
   does not hold (neither a ledger custom domain nor a ledger mail zone), and a
   mail zone while a kept custom domain lies in it (`release::wanted`).
2. The plan shows `release_domain` for a custom domain still served by one of
   the instance's Workers, with Cloudflare's id for it; the apply deletes
   exactly that attachment, so Cloudflare removes its DNS record and
   certificate, and refuses when it changed. A hostname none of its Workers
   serves any more is only forgotten. `release_mail_zone` changes nothing in
   the account: Email Routing and the catch-all stay for whoever takes the
   zone. The ledger forgets the hostname, the zone and the zone's literal
   rules, so a retire no longer reaches them.
3. In a shared account the incumbent's apply also drops its claim on the
   hostname and the zone from its reviewed zones (`cf.tenancy.release`, under
   its own active reservation only), so its next re-review no longer expects
   the zone's catch-all to reach its mail Worker. A tenant cannot release this
   way.
