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

Unlink retains the reservation. Releasing or transferring the zone requires
a future workflow that reconciles its routing and dependent claims. Zone
ownership does not grant historical mailbox import to a shared tenant.
