# The blog capability: template `blog@1` and its renderer

Status: **phase 1 landed** (`d514e65`, landing `3akpW-sCEHBdpKtv`, 2026-11-22). Phases 2 and 3 are
next; the renderer moves to the `sites` Worker in workers-split.md's phase 2. The person approved
the design and the extra fields (through the parent session). Branch
`claude/blog`. Preview: https://claude.ai/artifact/JQPrj9GRS8WaQWoGMijnBk (home page and one post,
rendered by a Rust spike from the real content).

`blog@2` (a hero and a timeline home page, on `pigeon-timeline`) is built alongside `blog@1`; see
[`blog@2`](#blog2-a-hero-and-a-timeline-home-page) below and [timeline.md](timeline.md).

## Goal

The person's words: "build a blog capability that brings over the static site and design of the
site (the new one) that the consumer then uses".

- pigeon owns the blog's design as a versioned template, `blog@1`.
- A consumer repository holds only content and settings. The first consumer is
  `example-owner/incumbent-a`, set up by a separate move.
- pigeon turns that repository into static files that look and link like incumbent-a.example.test.

Hard lines:
- No new policy rules.
- Tests only in `tests/smoke.rs`, which stays under 60 s.
- Nothing in the incumbent-a Cloudflare account is created or changed by this plan.

## Ownership

| Who | Owns |
| --- | --- |
| This plan | The template, the renderer (consumer repository in, static files out), `.pigeon/site.toml` validation, and showing the template and version in the architecture and console |
| linked-accounts ([linked-accounts.md](linked-accounts.md)) | Instance records, the GitHub App, build triggering, fetching the repository, uploads (blobs, manifest, `live`), serving, the subdomain and the cutover |

## What is true today (read 2026-11-22)

From `example-owner/pigeon`:

- **Config.** `workloads/incumbent-a.example.test/blog/config.yaml` pins template `blog` **1.0.2** with
  features `[math]`. It also sets the site metadata, `author.alternate_names`, the nav and the
  manifest icons.
- **Template source.** It lives in `src/pigeon-site-templates/blog/`, a Zola theme tagged
  `site-template-blog/vX.Y.Z`. The latest version is **1.0.5**. It contains:
  - `templates/`: `base`, `header`, `index`, `post`, `page`, `tags/list`, `tags/single`,
    `changelog`, `posts_feed.xml` and `robots.txt`;
  - `static/assets/css/`: `main.css` (24 KB), `tokens.css` and `pigeon.css`;
  - `scaffold/`: `config.toml`, the `posts` and `pages` sections, `manifest.json`;
  - `schema.json` and `template.yaml` (the features and their defaults).
- **"The new one".** The 1.0.2 → 1.0.5 diff changes only the look:
  - It adds `tokens.css` and `pigeon.css` (the app's look: dot grid, ink and accent colours, a
    round avatar, cards with a hard shadow), from change !817.
  - `look.color` defaults to `pigeon`; `gameboy` stays selectable.
  - Markup, URLs and settings are unchanged.

  The live site is still on 1.0.2 (`gameboy`) because its config was never bumped. So `blog@1`
  carries 1.0.5's design. The colours change and nothing else does.
- **Build.** The old harness assembles the theme and runs Zola 0.23.6 with
  `SITE_COMMIT_SHA=<short sha>`:
  - Features are the template's defaults, plus those listed, minus `no-<feature>`. Defaults on:
    `feed`, `fonts`, `commit`. Live therefore has `feed`, `fonts`, `commit` and `math`.
  - `base_url` is `https://incumbent-a.example.test`.
- **Content.** about 60 posts and a couple of pages, plus about 100 files (about 30 MB) under `assets/`.
  - Front matter: TOML `+++`, with `title`, `date`, `description`, `aliases` (6 files),
    `[taxonomies] tags` (53 posts) and `[extra] og_image` (20).
  - Markdown with raw `<figure>`/`<img>` HTML, one table, plain fenced code. No shortcodes, no
    `@/` links. No post uses math today.
- **Links that must keep working.** 45 links go to `/pages/names/`, an alias of
  `/pages/lineage`. There are also `changelog/…` aliases for four posts and one old post slug.
- **Checking against Zola.** Zola was not run here: building it in this session was refused, as
  running it was in linked-accounts phase 0. Its rules below were read from its source at
  `v0.23.6`. The live site is not reachable from this session's network.

## Decisions

### 1. The consumer repository

```
.pigeon/site.toml
content/posts/YYYY-MM-DD-slug.md
content/pages/name.md
static/            copied as-is, same paths (static/assets/x → /assets/x)
```

`.pigeon/site.toml`, converted from today's config.yaml:

```toml
template = "blog@1"
features = ["math"]          # optional: template defaults plus these; "no-feed" turns a default off

[site]
title = "Alex Example"
short_name = "incumbent-a"
description = "Notes, projects and photos."
intro = "Hi, I’m Alex Example. This is my digital shoebox — …"   # Markdown
avatar = "/assets/images/site/avatar.png"
social_preview = "/assets/images/site/social_preview.png"
author_page = "/pages/about"
author_name = ""             # optional: the byline and JSON-LD name; defaults to title
alternate_names = ["Alex Sample", "A. Example"]   # optional
[[site.nav]]                 # in order
title = "About"
link = "/pages/about"

[[site.icons]]               # optional: the manifest's icons
src = "/assets/images/site/icon-192.png"
sizes = "192x192"
type = "image/png"
```

Unknown keys are refused. `static/` must hold the favicons `base.html` links
(`/assets/images/site/{favicon-16x16,favicon-32x32,apple-touch-icon}.png`), and must not hold a path
the renderer generates (`manifest.json`, `robots.txt`, `sitemap.xml`, …).

- **Two keys beyond the agreed list.** `alternate_names` (the home page's JSON-LD) and `icons`
  (the manifest) are optional additions. Without them, today's output would lose both.
- **Also optional:** `[site.look]` (`color` is `pigeon` by default; `gameboy` keeps today's
  colours), plus `[site.labels]`, `[site.banner]`, `[site.theme_color]` and `[site.og_image_size]`,
  with the template's defaults.
- **Front matter**, TOML `+++`:
  - Posts: `title` and `date` are required. Optional: `description`, `updated`, `aliases`,
    `[taxonomies] tags` and `[extra] og_image`.
  - Pages: `title` is required. Optional: `description`, `aliases` and `[extra]`.
  - `aliases`, `updated` and `og_image` are beyond the agreed list. Today's content uses them.
- **Nothing about hosting goes in the repository.** `base_url`, the commit and the commit's date
  come from the deploy. Infrastructure, build and secrets stay in pigeon.

### 2. The renderer: pure Rust in `pigeon_core::blog`

```rust
pub fn render(input: &Input) -> Result<Output, Vec<Problem>>

pub struct Input {
    site_toml: String,
    posts: Vec<(String, String)>,     // file name, text
    pages: Vec<(String, String)>,
    statics: BTreeSet<String>,        // paths under static/, never their bytes
    base_url: String,                 // from the instance record, e.g. https://incumbent-a.example.test
    commit: String,                   // short sha, for the footer
    commit_year: u16,                 // the footer's year, instead of now()
}

pub struct Output {
    files: BTreeMap<String, (Vec<u8>, &'static str)>,   // path → bytes, content type
    statics: Vec<String>,             // copied from static/ to the same path
    template: &'static str,           // "blog@1"
    version: &'static str,            // "1.0.0"
    digest: String,                   // sha256 of the template's embedded files
}
```

- **No I/O, no clock, no environment.** The same `Input` gives byte-identical `Output`:
  - maps are ordered;
  - posts sort by date, newest first, ties by file name;
  - the feed's `updated` is the newest post date;
  - the sitemap is sorted by URL.
- **Problems** name the file and line and say how to fix it:
  - an unknown key, with the nearest known one;
  - a file name that is not `YYYY-MM-DD-slug.md`, or a date prefix that differs from `date`;
  - an avatar, social preview, icon or `og_image` path missing from `static/`;
  - `author_page` or a site-relative nav link that names no page;
  - two files answering one URL (an alias, a page, a static file);
  - `template` other than `blog@1`.

  Every problem is reported at once, not only the first.
- **Markdown follows Zola 0.23.6.**
  - pulldown-cmark 0.13 with tables, footnotes, strikethrough, task lists and heading
    attributes. No smart punctuation.
  - Headings get `id`s, slugified as Zola does, with `-1` and `-2` for repeats.
  - Fenced code renders as `<pre><code data-lang="x">` (no highlighting).
  - Raw HTML passes through.
  - Math stays client-side: KaTeX from jsDelivr, pinned with SRI, as today. Markdown escapes
    apply as they do in Zola.
- **The templates are Rust functions, not a template engine.** Each is transliterated from the
  upstream file and names that file. Escaping goes through one helper.
  - This avoids Tera or minijinja in the Worker, and the templates are checked at compile time.
  - The cost: changing the design means changing Rust. It lands through the gate like any other
    pigeon change.

### 3. The output, URL for URL (as Zola builds today's site)

| Path | From |
| --- | --- |
| `/index.html` | The intro, then every post grouped by year |
| `/posts/{slug}/index.html` | Each post. `{slug}` is the file name after `YYYY-MM-DD-` |
| `/pages/{name}/index.html` | Each page |
| `/{alias}/index.html` | Zola's redirect page, for each alias (`/pages/names/`, `/changelog/…/`, `/posts/i-have-an-dedicated-office/`) |
| `/posts/posts_feed.xml` | Atom, every post, as `posts_feed.xml` |
| `/tags/index.html`, `/tags/{tag}/index.html` | The taxonomy. Zola renders it even though the `tags` feature (post links) is off |
| `/sitemap.xml` | Zola's format: pages with `lastmod`, the home page, the taxonomy pages |
| `/robots.txt`, `/manifest.json`, `/404.html` | `robots.txt` and the manifest from the template; Zola's built-in 404 page |
| `/assets/css/{main,tokens,pigeon}.css` | The template |
| `static/**` | Copied to the same path |

`/posts/` and `/pages/` have no index (`render = false`, as today). A site-relative link in
content is left as written.

**Departures from today's bytes, all intended:**
- the colours (decision "the new one" above);
- the feed's `<generator>` names pigeon rather than Zola;
- the footer's year is the commit's year rather than the build's.

### 4. Where it runs: in the Worker, during linked-accounts' deploy step

Content is about 60 small Markdown files, and a render takes milliseconds. Running it in the
Worker removes several pieces from linked-accounts phase 4:
- the `pigeon-ci-site` image and Zola;
- a gate change;
- the job-side GitHub git route;
- the `/sites/build` upload.

Agreed with the linked-accounts planner (2026-11-22). That planner dropped the CI site job, the
Zola image and `/sites/build`. How a deploy uses the renderer:
1. The deploy reads the repository through the GitHub App: the recursive git tree at the pushed
   commit, then only the blobs whose git sha it hasn't stored yet.
2. It passes the text files and the list of static paths to `render`.
3. It streams static bytes straight to blobs: the renderer never holds images.
4. It writes `Output.files` as blobs, then the manifest, then flips `live`.

A render that returns problems deploys nothing and reports them: on the GitHub deployment status
and the console's Deploys section.

**Bundle size.**
- Measured with the spike: pulldown-cmark compiled to wasm32 (`opt-level = "z"`, LTO) is
  **313 KB raw, 105 KB gzipped**.
- The template adds about 60 KB of text.
- Phase 1 measures the platform's bundle before and after. Fallback if it doesn't fit: run the
  same `render` as a small binary in a CI job. The interface doesn't change.

### 5. Versions

- `blog@1` is a major line. Within it, changes keep URLs and `site.toml` keys working: fixes and
  look tweaks only. A breaking change becomes `blog@2`, embedded beside `@1`. A consumer moves to
  it by editing `template`.
- `site.toml` pins the major version. Each deploy records the exact version (`1.0.0`, from
  upstream 1.0.5) and the template digest.
- Rollback flips `live` to an earlier manifest. Blobs are content-addressed, so a rollback
  restores the exact bytes even after the template has moved on.
- Provenance is in `src/core/src/blog/v1/UPSTREAM.md`: upstream path, tag
  `site-template-blog/v1.0.5`, commit `a7a7de43`, and licence GPL-3.0-or-later, the same as
  pigeon.

### 6. The architecture model and console

- **Per deploy.** Agreed with the linked-accounts planner: no record change. `SiteRecord.build`
  is `.pigeon/site.toml`, and the template is read from it at deploy time. Each deploy record keeps
  `template`, `template_version`, `template_digest`, the commit and any problems.
- **One render per deploy.** `base_url` is `https://{the zone target}`, and the same files are
  served on the preview, the subdomain and the zone. Every link and asset in the output is
  root-relative. `base_url` appears only where an absolute URL is required: canonical,
  `og:url`/`og:image`, JSON-LD, the feed, the sitemap and robots.txt.
- **Console.** The Instance tab's **Sites** section shows, per site, the live deploy's
  `blog@1 · 1.0.0`. The Deploys list shows each deploy's version.
- **Architecture.** The instances layer draws each site with its template and version, read
  from the instance record and the site's live deploy. It is still one Directory read, cached per
  record version and live pointer, as linked-accounts decision 8 has it.
- **Code-derived model.** The `blog` capability gets a footprint: the template versions it
  embeds, and no hostnames or bindings of its own.

## Phases

Each phase is one landing, checked before the next. Executors are AI Gateway models
(`models_submit`), each given one whole file with the interface and the upstream template or
Zola rule it follows. I read every line, run fmt, clippy and the smoke suite, and land.

| Phase | What | Live change | Who |
| --- | --- | --- | --- |
| 1 | `pigeon_core::blog`: `site.rs` (site.toml and validation), `content.rs` (front matter, names, aliases), `markdown.rs` (Zola's rules), `pages.rs` (the templates), `feeds.rs` (Atom, sitemap, robots, manifest, 404, alias pages), `v1/` (CSS byte copies, UPSTREAM.md), `render`. Smoke scenario `blog_renders_a_consumer_repo`: an inline `example.com` fixture with two posts, a page, an alias, a tag and a bad file; it checks URLs, problems and that two renders give the same bytes. `cargo run -p pigeon-core --example blog -- <repo> <out>` for local previews. Bundle size measured | none (code only) | executors (`claude-sonnet-5-5`: markdown, feeds, pages); me (site, content, render) |
| 2 | Fidelity: render today's content (converted in a scratch directory; the real move is separate), compare every URL Zola would produce, and republish the preview from the real renderer. With the person's approval of the read-only hosts `incumbent-a.example.test` and `www.incumbent-a.example.test` for this session, fetch live `/sitemap.xml` and check every live URL has a file in the output | none | me |
| 3 | With linked-accounts phase 4: the deploy calls `render`; the deploy record carries the template version; the console Sites/Deploys and architecture instances layer show it; the `blog` footprint | with that phase | me; linked-accounts planner |

## Open questions for the person

1. **The look.** `blog@1` uses the new `pigeon` colours. incumbent-a.example.test changes colour at the
   cutover; URLs and markup don't. Is that what you want? `look.color = "gameboy"` keeps today's
   colours if not.
2. **Keys beyond the agreed layout.** OK to add `alternate_names`, `icons` and the optional
   `look` to `site.toml`, and to keep `aliases`, `updated` and `og_image` in front matter? They
   are needed for today's output and links.

## Log

- 2026-11-22: phase 1 landed (`d514e65`). The renderer uses no other pigeon-core module, so
  the workers-split plan (phase 2, task T11) can move `src/core/src/blog*` unchanged into
  `src/sites`. Until then, edits to it serialize with every other landing, so they wait.

- 2026-11-22: phase 1 built. `pigeon_core::blog` has `site`, `content`, `markdown`, `pages`,
  `feeds`, `v1/` (CSS byte copies and `UPSTREAM.md`) and `render`. Also new: the example
  `cargo run -p pigeon-capabilities --example blog --target x86_64-unknown-linux-gnu -- <repo>
  <out> [base_url]`, and the smoke scenario `blog_renders_a_consumer_repo`. The suite runs in
  11 s.
  - **Real content.** example-owner/incumbent-a renders with no problems: 84 files
    and 102 static. Every root-relative `href` and `src` in the output resolves to a file.
  - **Escaping.** Text is escaped as Tera escapes it (`/` as `&#x2F;`), so the HTML matches what
    Zola writes byte for byte where the templates allow.
  - **Departures found while building.**
    - Tag pages link posts root-relative, and alias pages redirect root-relative.
    - The tag page's description escapes its quotes. Upstream leaves them unescaped, which ends
      the attribute early.
    - Zola transliterates non-ASCII letters in heading ids; this drops them. Today's content has
      none.
    - Footnotes use pulldown-cmark's markup, not Zola's. Today's content has none.
  - **Bundle.** The platform's wasm today is 11.4 MB raw, 3.0 MB gzipped (release build, before
    wasm-opt). The renderer is not linked until phase 3 calls it. The spike measured it at about
    105 KB gzipped.
  - **Executors.** None were used. The Pigeon connector's sign-in lapsed mid-phase, so
    `models_submit` was unavailable, and I wrote `pages.rs` and `feeds.rs` myself.

- 2026-11-22: design. Read: the old repository (template 1.0.2 to 1.0.5, harness, content), Zola
  0.23.6's markdown and sitemap code, and pigeon's instances and linked-accounts work.
  - A spike rendered the home page and one post with pulldown-cmark. Its wasm size was measured.
  - Building Zola for a byte comparison was refused in this session.
  - The interface was proposed to the linked-accounts planner, and they agreed: it runs in the
    Worker, the tree and blobs are read through the GitHub App, and there is no record change.
    They move the content into example-owner/incumbent-a with the `site.toml` schema above.
    `/pages/names/` stays an alias on `lineage.md`.

## `blog@2`: a hero and a timeline home page

Status: **built** on `claude/clever-bardeen-ofc39d` (2026-11-29), not landed. `blog@1` renders
byte for byte as before (a `content/timeline.toml` beside it is ignored), and its digest is
unchanged. `pigeon-blog` carries both: `TEMPLATES` is `[blog@2 2.0.0, blog@1 1.0.0]`, and the
changelog's 2.0.0 entry is breaking, with its migration. A site moves by changing `template`;
an instance whose blog pin is `^1` stays on `blog@1`.

- **Kept from `blog@1`:** posts, pages, aliases, tags, the feed, the sitemap, `robots.txt`, the
  manifest and the 404 page, at the same URLs, from the same content and front matter.
- **New:** pigeon's look (`/assets/pigeon/blog.css`: the console's r5 tokens with an accent
  purple, orange posts and green places, light and dark by the system theme, system fonts); no
  top bar; a hero on the home page; the home page is one timeline; posts and pages lead home
  by a breadcrumb, with a byline, RSS and back buttons and links to the newer and older post; the
  footer is `© {author} {year} • RSS` left and "Powered by [mark] Pigeon" right, on the page
  column's edges.

```toml
template = "blog@2"
features = ["tags"]          # optional: feed (default on), tags, math; "no-feed" turns feed off

[site]
title = "Sam Placeholder"
description = "Notes from a made-up life."
short_name = "sam"           # optional, as in blog@1: short_name, social_preview, author_page,
author_page = "/pages/about" # author_name, alternate_names, [[site.icons]], [site.labels],
                             # [site.theme_color], [site.og_image_size]

[site.hero]
image = "/assets/sam.png"    # a site path; static/assets/sam.png must exist
image_alt = "Sam, smiling"
headline = "Hi, I'm Sam. This is my digital notebook and"
line_break_after = "digital" # optional: the word that ends the first line on wide screens
typed = ["time capsule", "portfolio", "proof I was here."]   # optional
bio = "I fix old bicycles in [Exampleton](https://example.org/town)."   # optional, Markdown

[[site.hero.link]]           # optional, in order: squarish buttons
title = "Code"
href = "https://code.example.org/sam"   # a site path, #fragment, http(s) or mailto URL
```

`intro`, `avatar`, `nav`, `look` and `banner` are `blog@1`'s and refused here, as is every
unknown key. A problem names its file and line (`.pigeon/site.toml: line 10: site.hero.image
`/assets/gone.png` is not under static/: add static/assets/gone.png`).

- **The headline** is an `<h1>`: the text up to `line_break_after` never wraps above 620px (below
  it, the text wraps naturally), then the rest, then the typed words, whose last entry is in the
  HTML. The script shows the first at once, deletes it, types the next, and stops on the last;
  the cursor keeps blinking. With reduced motion or no script, the last one shows. The `<h1>`'s
  `aria-label` is the final sentence (`headline` + last entry); the drawn text is
  `aria-hidden`.
- **The bio** wraps just short of the headline's first line (the script measures it; else 36em).
  Its raw HTML is shown as text, and a link or image whose address is not a site path,
  #fragment, `http(s)` or `mailto` URL keeps only its words.
- **The template name** is read once (`site::major_of`): `blog@N` with `N` written plainly;
  `blog@02` or `blog@+2` names no template and is refused.
- **The links** sit top right beside the headline from 1000px, else under the bio, left-aligned.
  `http(s)` ones open in a new tab with an arrow and are the JSON-LD person's `sameAs`.
- **The timeline.** The posts are an events track built in code (`id = "posts"`, "Posts",
  orange, `fixed`, each linking to its post). When `content/timeline.toml` exists (the format
  `pigeon_timeline::parse` reads, as for `timeline@1`), its tracks follow, for instance a
  `groups` track of names (accent, `fixed`) and a `spans` track of places `inside` it (green,
  `toggle = "off"`). The combined timeline is checked with `pigeon_timeline::validate`; a data
  track may not take the id `posts`; a redacted text may not appear on the home page, where
  the timeline is drawn, and the item's text as written that holds it (a label such as
  `Quinn Doe` for `redact = "Quinn"`) may not appear in any other file the blog generates
  (posts, pages, feed, sitemap, manifest, tags, aliases), so a post may quote another `Quinn`
  (see timeline.md for how it reads them).
  Without the file the home page is the posts on the spine; with no posts and no file, a line
  says there is nothing yet.
- **The switch row** ("Show on the timeline", drawn by the blog through
  `pigeon_timeline::render_fragment_with_key`, when there is more than one track): the side
  tracks on the left, a short stretch of spine, the events tracks at the right edge; fixed tracks
  are labels, the others switches the timeline's script runs and remembers. It is drawn when
  there is more than one track or any track is a switch. The blog's script
  lines the stretch of spine up with the timeline's (CSS estimates it without a script).
- **Files it serves as they are** (the template digest, pinned in the smoke suite):
  `/assets/pigeon/{blog.css, blog.js, timeline.css, timeline.js, mark.webp}`. The favicons are
  `blog@1`'s, under `static/`.
- **Smoke:** `blog2_renders_hero_and_timeline`, `blog2_problems_name_file_and_line`.

## Instance publishing profiles and immutable releases

An approved instance may set `publishing: {"state":"enabled","site":"blog"}` to select a
site by name or `{"state":"disabled"}` to turn publishing off. Records without the field
keep their first-site behavior and continue writing the legacy commit pointer. The regular platform MCP endpoint keeps its tool inventory.
`POST /mcp?instance=<id>` exposes that instance's publishing tools and binds their instance
argument. Generic and unrelated tools are unavailable on the scoped endpoint. Direct and
scheduled publishing both enter the Sites Worker and check the approved profile before
requesting credentials, and Sites verifies that the linked credential matches the account
in the approved instance record. Public site reads use the existing serving path.

The Rust renderer remains in `src/blog/`. A release records the content commit, exact
template version, template asset digest, renderer source digest, and base URL. The release
ID hashes those inputs and the output manifest. Sites writes blobs, then the manifest and
release metadata, and only then switches `live`. Manifest key structure is unchanged and
serving Workers already treat the pointer as an opaque string, so old commit pointers
continue to serve. Upgrade the generated site Worker before approving an immutable publisher
profile so its `x-pigeon-commit` header keeps reporting the underlying content commit.
The upgraded reader also reports `x-pigeon-release`. `site_rollback` verifies an immutable release belongs to the same
instance and target before switching the pointer. Publishing and rollback use the current
last-successful-pointer-write behavior.
