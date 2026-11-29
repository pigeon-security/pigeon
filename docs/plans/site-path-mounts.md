# Sites on a linked hostname path

In **Overview → Record → JSON**, add a separate site with one target of kind
`path_mount`. The target's hostname must be in one of the linked instance's
zones. Its segment uses lowercase letters, digits, and hyphens, without a leading
or trailing hyphen. This example illustrates the record fields.

```json
{
  "name": "housing-instability",
  "bucket": "willowgraysen-site-housing-instability",
  "build": "workloads/housing-instability",
  "targets": [
    {"kind": "path_mount", "hostname": "willowgraysen.com", "segment": "housing-instability"}
  ]
}
```

Use a separate private R2 bucket for each mounted site. A path-mounted site's
release has one canonical base URL, so the mount is its only target. Use
**Capabilities → Site passkeys** to protect a mount and choose who can sign in.
Review and approve the instance plan to bind the bucket and register the mount.
Select the mounted site in **Capabilities → Publishing**, then publish through
**Site → Deployments**. The release lives in the
instance's linked Cloudflare account.

The linked Worker matches the first path segment literally. A request to a
mount without its trailing slash redirects to the canonical URL and keeps the
query. Descendants and missing files stay inside that mount. On
`willowgraysen.com` the existing redirect to `noisypigeon.com` still handles
the root and paths outside configured mounts.

Protecting a mount gates its HTML, direct assets and error pages before any
R2 read. Passkeys use the hostname as the WebAuthn relying party and each mount
keeps its own path-scoped session. Trusted sign-in endpoints are reserved
under the mount's `_pigeon/` path.

Public mounted documents run in a sandbox with an opaque origin. Classic
presentation scripts can run, while same-origin storage, fetches, and module
loading may be unavailable. Protected mounted pages keep their origin so the
browser can send the path-scoped cookie for styles and images. Those pages are
static because their sandbox disables scripts and forms. Use a dedicated
hostname for a protected application that requires scripts.

A mount's optional `build` field selects a directory in the approved repository.
The directory contains its own `.pigeon/site.toml` and template inputs. Without
`build`, Sites reads the repository root. Generated navigation and assets use the
mount's base URL. Handwritten assets should use that base or relative links.
Release object paths stay relative to the site.
