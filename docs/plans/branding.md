# The `branding@1` template: the pigeon.dev page

Status: **built** (2026-11-30) on `claude/branding-template`; not yet live (deploy steps below).
**Deprecated** (2026-12-03) in favour of `fly@1` (docs/plans/fly-template.md): it keeps rendering
unchanged for the records that name it (pigeon.dev), and new sites should name `fly@1`.

## Why

pigeon.dev was redesigned (an approved single-file mockup: a dotted hero with the app icon and
wordmark, "It happened. / Proof is in the [typed word]", six "What pigeon does" tiles, "How
pigeon works" in four steps, and a footer). The page it replaces is the `landing@1` template,
and the person finds that name confusing next to the Lander's *landings*. So the new page is a
new template, `branding@1`, beside `landing@1`, which stays unchanged for the records, pins and
tests that use it.

## What

- **Crate `pigeon-branding`** (`src/branding`), a peer of `pigeon-landing`: `.pigeon/site.toml`
  (template, title, description, `[footer]` with `text`, optional `alternate` and `link`) and
  `content/index.toml` (`[hero]`, `[features]` with `[[features.tiles]]`, `[steps]` with
  `[[steps.items]]`) to `index.html`, `404.html`, `assets/branding.css` and the mark and icons.
  Each tile and step has a `visual` of a fixed `kind` with that kind's few fields: tiles
  `merge`, `search`, `anomaly`, `layering`, `log`, `vault`; steps `setup`, `files`, `chat`,
  `report`. Wide steps (`wide = true`) come first, on their own row. Unknown keys and kinds,
  pictures it cannot draw, bad links and addresses are problems with their file and line.
- **Pure.** No I/O, no clock. The typed words' order and the dots' paths come from a seed
  (sha256 of `content/index.toml` and the commit), so a commit always renders the same bytes,
  and a new commit reshuffles them. `"uncertainty."` (`last_word`) is always typed last.
- **Versioned** as `docs/plans/versioning.md` says: `VERSION = "1.0.0"`, a `CHANGELOG` entry,
  the template digest (stylesheet and images) pinned in the smoke suite, a `branding` component
  and pin in pigeon-sites (`versions.rs`, `deploy.rs`), and `Template::Branding` in its
  dispatch (`templates.rs`). `ci/workers.toml` puts `src/branding/*` in the sites lane.
- **Home publishing** accepts it: see platform-self-hosting.md, "Home publishing accepts
  `branding@1`". The record names the template; content and record must agree.
- **`site/`** is a neutral example of the branding template in the shape of the pigeon.dev page. The live
  page's own content is private, in the site's bucket (site-private-source.md). Preview:
  `cargo run -p pigeon-capabilities --example branding --target x86_64-unknown-linux-gnu -- site <out> [commit]`.

## 1.1.0: reader-first blocks

The page was reworked around the reader (feedback that "What pigeon does" led with a technical
schema): who it is for, what they get, then how it works. `branding@1` 1.1.0 adds, all optional,
so 1.0.0 content renders unchanged:

- `[familiar]`: a label, a heading, one to nine `quotes` (the template adds the quotation
  marks) in a grid, and a note (`note_lead` in bold, then `note`).
- `[outcomes]`: numbered `items` (title and text) beside an optional `timeline` of dated
  `events` (`date`, `text`, `source`, optional `flag`; a flagged event gets the accent dot).
- `[before]`: a title and one to eight points (`lead` in bold, then `text`, a `link`, or both;
  links are checked like the footer's).
- `[story]`: a title, `paragraphs`, a `signature`, and a `photo` (`src`, a site path of an image
  under `static/`, which must exist; `alt`; `paragraph`, the one it floats in).
- `[closing]`: a title, a line and an optional email button; beside the story when both exist.
- Steps without a `visual` render as text; a row whose steps have none is `steps3 lite`.
- Tile picture `excuses`: monthly amounts `before` (grey) and `after` (pink) a turning point
  (`access`), a dashed line at `cap` (`cap_label`), and one to three `excuses`, each an extra
  `amount` stacked on its `month` in its own colour, with its `text` in a legend and an optional
  `note` beside the bar.

The blocks render in a fixed order: hero, familiar, outcomes, before, steps, features, then the
story beside the closing. The pigeon.dev story, photo and footer are the person's own and are
kept in the private source (site-private-source.md); `site/` holds placeholders.

## Deprecated in favour of `fly@1`

`fly@1` (docs/plans/fly-template.md), carried by the same crate, is this template with one
difference: the hero draws only the doubtful (wandering) walks, in the accent, back to back about
a second apart, and no calm walks. `branding@1` is deprecated in its favour, with no change in
behaviour: still 1.1.0, the same template digest, and its pages pinned byte for byte in the smoke
suite (`branding_template_output_unchanged_by_fly`).

`fly@1` 1.1.0's `[hero] wordmark_accent` (the wordmark's ending in the accent) is `fly@1`'s
only: `branding@1` refuses a non-empty one with a content problem, as it refused the unknown key
before, so its pages do not change.

`fly@1` 1.2.0's `[closing] note` (a muted line after the closing's email button, past a `•`) is
likewise `fly@1`'s only: `branding@1` refuses a non-empty one with a content problem, so its
pages do not change.

## No script

The apex is served by core under `home::CSP` (no `script-src`, `default-src 'none'`) and a
serve-time filter that refuses any `<script`, `javascript:` or `on…=` attribute. That stays.
The mockup's script is replaced by:

- **The typed word**: every word is stacked, hidden, in one grid cell, so the slot is as wide as
  the longest word and nothing after it moves. Each word is also written as one-letter spans
  whose size is `clamp(0, --c - --j, 1) * 1em`, where `--c` (a registered `@property` integer)
  counts the letters typed; each word has its own keyframes in the page's `<style>` that type
  it (85 ms a letter), hold it (2.4 s), delete it (45 ms a letter) and hand over to the next, in
  one shared cycle. The caret follows the last letter and blinks. Reduced motion: the first word
  stands still, no caret.
- **The moving dots**: an inline SVG computed in Rust (`dots.rs`), bottom-anchored and centred
  like the background's dots, so every lit dot sits on a grid dot. Calm walks (pink, three
  strands, right to left, straight or stepping down, then a right-angle turn down and back to
  the right) alternate with doubtful ones (dull, one strand that starts as three, left to right,
  pausing, drifting and going back over itself; most give up and go back). Each walk is a dot
  pattern masked by its path stroked with dash windows that end at the head; SMIL `<animate>`
  slides them along (`stroke-dashoffset`), so dots light as the head arrives and fade behind
  it; `<animateMotion>` moves the head. Reduced motion: hidden.
- **The footer's second line**: a visually hidden checkbox and its label; `:checked` swaps the
  two wordings. Keyboard-operable, no script.
- Fonts are the system stack (the CSP allows no web fonts); the mark is an `<img>` of
  `/mark/head.webp`.

The smoke suite (`branding_template_renders_the_pigeon_dev_page`) renders the example `site/` and
passes every file through `site_publish::scriptless`, core's own serve-time check.

## Remaining deploy steps

1. Land `claude/branding-template` (it changes `ci/workers.toml`, so it waits for the person's
   delegate). It deploys pigeon-sites (the template) and core (the record and publishing checks).
2. Propose the home record change with `instance_propose` and approve it with the passkey:
   `sites[0].template: "branding@1"` on `pigeon.dev` (site `landing`, `build: "site"`). Until
   then `site_deploy` refuses the new content ("the instance's record builds this site from
   landing@1"), and the live release stays as it is.
3. `site_deploy {instance: "pigeon.dev"}` (passkey), then check `https://pigeon.dev/` serves
   the new page with `x-pigeon-release` and the CSP, and `/architecture.json` still names main.
