# The home site's private source

Status: **built** (2026-12-02). The person's steps below are not done yet.

## Why

The repository is public (AGENTS.md, "Public repo"). The pigeon.dev page's content was in it:
`site/` held the person's story, photo, name and legal name. The person decided that the content
moves to private storage and the repository keeps only a neutral example. pigeon.dev must keep
showing the same page.

## How the page was published before

- The home record names one site, `landing`, built from the branding template, with `build: "site"`. Its
  `publishing` profile names that site (platform-self-hosting.md, "As built (L2–L3)").
- `site_deploy {instance}` for the home instance is served by core (`instances/home_site.rs`). It
  read the record's Artifacts repository at `rev` (`main` by default) under `site/`. pigeon-sites
  rendered it (`site_build`). Core staged the release in the site's bucket and moved `live`, with
  a minted `instance_home` token.
- Core serves the apex from `live` over the `HOME_SITE` binding (S1). Nothing publishes on its own:
  a landing changes no release. Only a `site_deploy` or `site_rollback` moves `live`.

## The design

The private source lives in the site's own bucket, under `source/`. Core already reads and writes
that bucket with the `instance_home` token, so nothing new is provisioned and no record changes.

- `source/{site}/{commit}/{path}`: the files of the content root, as read from the repository at
  `commit`.
- `source/{site}.json`: the pointer, `{"commit", "digest", "files"}`, written after the files.
- The apex serves only paths a release manifest names, which point at `blobs/`. Nothing under
  `source/` is ever served.

`site_deploy` for the home instance (`home_site::source_of`):

| Arguments | What it does |
| --- | --- |
| none, or `rev: "main"` (the console's default) | Publishes the private source. Refuses while the bucket has none, so nothing is published (`NO_SOURCE`). |
| `rev: "<40-character commit>", import: true` | Reads the repository at that commit under `build`, renders it, stores what it read as the private source, then publishes it, all with one token (`import_and_release`). |
| any other `rev` without `import`; `import` with a branch or a short id | Refused. |

- **Which commit a release names.** A deploy of the private source names the commit it was
  imported from while the files are unchanged, so it builds byte for byte the release the import
  built. The branding page is seeded by the content and the commit. If a file was edited in
  the bucket after the import, the release names the files' sha256 instead (`source_digest`).
- **Limits.** The private source is read within the same limits as a repository (`LIMITS`: 256
  files, 8 MiB, 8 directories, 512-byte paths). Paths are checked as repository paths are.
- **Linked instances.** They are unchanged. pigeon-sites refuses `import`.
- **The approval text** for an import is "Store the site for {instance} at commit {rev} as its
  private source, and deploy it" (`approvals::plain_call`).
- **The repository's `site/`** is now a neutral example of the branding template: the same blocks, with
  placeholder story, signature, footer and link, and a placeholder photo
  (`site/static/story/placeholder.webp`). The smoke suite still renders it.

### Why not something else

- **A private Artifacts repository.** Nothing creates or writes a second repository today. It
  would need a new repository, write credentials for the person, and a record change.
- **The instance record.** Records hold settings, not files: the photo would be base64 in the
  record, and every content edit would be a record approval.
- **Falling back to the repository when there is no private source.** That fallback would publish
  the neutral example to pigeon.dev on the next deploy. Refusing instead is the fail-closed choice.

## What landing this changes on pigeon.dev

Nothing. Landing deploys core and pigeon-sites, and neither moves `live`. The apex keeps serving
the release that is live now. Until the import below, a home `site_deploy` refuses and publishes
nothing.

## The person's steps

The home instance's id is `pigeon.dev` (or its id before the rename; `instances_list` shows it).
Under the current policy, `site_deploy` through MCP runs with no further approval (rule
`tools-run`). The console's Publish cannot import: it sends only `rev`.

1. **Copy the content into the private source.** Do this before the history rewrite
   (history-rewrite.md), which takes the content out of every old commit.
   1. Call `site_releases {"instance": "pigeon.dev"}`. Note the live release `R` and its `commit`
      `C`, a 40-character id.
   2. Call `site_deploy {"instance": "pigeon.dev", "rev": "C", "import": true}`. It answers
      `deployed: true`, `read_with: "Artifacts, stored as the private source"` and a `release`.
      - If that release is `R`, the page is byte for byte the one already live.
      - If it differs, pigeon-sites carries a newer branding template than when `R` was published.
        The page is the same content in the newer template. If anything looks wrong, call
        `site_rollback {"instance": "pigeon.dev", "release": "R"}`.
2. **Publish from the private source.** Call `site_deploy {"instance": "pigeon.dev"}`, or use
   the console's Publish. It answers `read_with: "the private source"`, `imported_from: "C"` and
   the same release as step 1.2.
3. **Check the live page is unchanged.**
   - `site_releases` shows that release live.
   - `curl -sI https://pigeon.dev/` shows `x-pigeon-release` with that release and
     `x-pigeon-commit: C`.
   - The page in a browser still shows the story, the photo and the footer.
   - `https://pigeon.dev/architecture.json` still names main's commit.

To change the content later, edit the files under `source/{site}/C/` in the bucket (for example
in the Cloudflare dashboard), then run step 2. The release then names the files' digest.

## Known limits

- The console's site footer (`app_site_footer`) reads `.pigeon/site.toml` from the repository at
  the live release's commit. Once `C` is rewritten away, or the release names a digest, it shows no
  footer. The page itself is unaffected.

## Smoke

`home_site_publishes_its_private_source`. Also `home_site_publishes_from_artifacts_with_a_minted_token`
and `branding_template_renders_the_pigeon_dev_page`, which now renders the neutral `site/`.
