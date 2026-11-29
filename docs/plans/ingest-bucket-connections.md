# Named Data Ingest bucket connections

Enable Data and Data Ingest on the instance, then open **Capabilities → Data Ingest
→ Bucket connections → Add connection**. Enter the connection name, provider, region,
bucket, and optional prefix. Scaleway also needs its project ID. DigitalOcean uses the
instance's approved team. Choose **Review source** and approve the instance record
change with a passkey.

The console opens the credential form after saving the source. Enter the key ID and
secret in the console and choose **Verify and save key with passkey**. The secret is
masked and excluded from the record approval. To update an existing connection, use
**Edit source**, **Set key**, or **Rotate key** in the same list.

Pigeon verifies a bounded listing in the approved scope before saving the key. Spaces also verifies the
key's permissions against the approved DigitalOcean team. The key is encrypted in the
Directory and never appears in the instance record, tool result or ingest approval.

A connection pin identifies the approved account and bucket scope plus the exact
credential generation. Changing the scope or rotating the key invalidates a previous
pin. The scope is the access scope only (provider, team or project, region, bucket,
prefix): re-pinning a Backblaze runner image keeps the key. See
[ingest-key-scope.md](ingest-key-scope.md). A named Spaces connection can reuse the old sealed Spaces key when both approved
bindings match exactly. Setting a dedicated key for the named connection takes over
from that fallback.

Use `data_ingest_connection_verify` with `instance` and `connection` to verify the
approved read-only source without creating an ingest approval. Use `data_ingest_plan`
with `instance`, `connection` and optionally a narrower `prefix` to review a run.
Named runs require a managed Data writer grant. The existing provider selectors
still use their established configuration.

To enable the managed destination, review and apply the standalone Data Worker's
instance plan. It installs the destination route and its D1 run-budget table. A
Backblaze Cloudflare run also needs one reviewed runner image pin for the instance.
Put it under a named Backblaze connection's `runtime`, or reuse the same existing
Backblaze runtime pin. Build the image from a revision that includes the managed
destination client.

The approval names the exact connection generation, destination Worker and
maximum number of write attempts and bytes. The runner receives a short-lived
grant for that run. Dry runs can write their progress and reports. A live run
may cover many listing pages when the whole prefix's `size_bytes` is declared,
within its live cap (10 GB unless the plan's `max_live_bytes`, which the person
approves, raises it); the grant is sized from the declared totals. Objects over
16 MiB go through the multipart publisher when the Data Worker reports it
configured, otherwise they are skipped and listed in the report (`too_large`).
One guard serves every host: `managed_destination::live_guard`
([ingest-throughput.md](ingest-throughput.md)).


### Owning-account source key staging

For a linked instance with a standalone Data Worker, **Use owning account** stages a
new slot for an existing named source. The instance record stores the generation in
`data.ingest.source_generations`. It carries no key bytes. After approving the change,
**Set** the read key in the drawer as for any connection: the write checks it against the
approved bucket prefix and stores it as `ACCESS_KEY_ID:SECRET_ACCESS_KEY` in that slot of
the owning Cloudflare account's Secrets Store (Workers scope), so nobody opens the Cloudflare
dashboard. The value passes through the platform once, as a pigeon-held key does, and is
never kept by it. Creating the secret by hand still works. Use a provider read-only key
scoped to the approved source.

Compute keys (Scaleway, DigitalOcean) work the same way: while the next slot is empty,
**Set** stores the credential there and registers that generation under one passkey
(`data-ingest-{scaleway,digitalocean}-compute-store`); a secret created by hand is still
pinned with **Register**. The drawer reads every connection's compute key at once, and a
lookup that does not answer in time shows "Couldn't check", never "Not set".

Review and apply the Data plan. It binds only the named slots in that account and
fails closed when a staged slot is missing. **Verify** uses the linked Data Worker for
a bounded list to verify read access. The home console only handles the reference
in this mode.

This step stages the registry, bindings, and owning-account read path. A source
marked owning-account cannot launch through a legacy runner. Leave an existing active connection in legacy mode until its
owning-account launch adapter is available. No existing home key or provider
credential is deleted by staging a linked slot.

The external-runner source transport uses a run-scoped grant rather than giving a
Droplet the Spaces key. Its owning Data Worker lists the exact approved prefix and
signs a short-lived provider GET URL for one object at a time. The runner downloads
bytes directly from the provider. The grant's run, generation, and narrower prefix
are pinned, and changing the bound generation makes existing grants unusable.
An owning-account Spaces run needs an applied Data Worker plan and a runner built
with this transport. The Droplet compute credential follows its separate setup.

For Backblaze, the owning Worker checks native authorization metadata for exactly
one approved bucket, endpoint and prefix with read-only permissions. A new named
Backblaze plan can launch from a verified owning-account slot. Its approved
start carries the generation reference. The Data Worker's IngestJob reads the
key locally for its own container and checks the reviewed source scope again.
