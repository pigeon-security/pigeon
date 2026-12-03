# The `fly@1` template, and `branding@1` deprecated

Status: **built** (2026-12-03) on `claude/fly-template`; not yet landed.

## Why

A new linked instance, `tenant-a` (a Shared Sites tenant), publishes a page in the shape of
pigeon.dev from its own GitHub repository, whose `.pigeon/site.toml` names `template = "fly@1"`,
through pigeon-sites' `site_deploy`. Its hero differs from `branding@1`'s in one way: only the
wandering dots, in pink. pigeon.dev (the home instance) keeps `branding@1`, which its record names,
so `branding@1` must keep rendering the same bytes.

## What `fly@1` is

`fly@1` (first released as **1.0.0**; now **1.2.0**, below) is `branding@1` 1.1.0 with one
visual difference (and, since 1.1.0, an optional accented ending to the wordmark; since 1.2.0,
an optional note after the closing's email button):

- **Same content.** The same `.pigeon/site.toml` (only `template` differs) and
  `content/index.toml` (hero, familiar, outcomes, before, steps, features, story, closing,
  footer), the same problems, the same pages, the same no-script rule (no `<script`, no
  `javascript:`, no `on…=` attribute; `site_publish::scriptless` passes every file).
- **The hero's dots** (`src/branding/src/dots.rs`): no calm walks. The three doubtful
  (wandering) walks are drawn from the same seed as `branding@1`'s (so the same paths), and run
  back to back: the first about 1 s after load, each next one about 1 s after the head before it
  leaves. The cycle restarts once the last walk's tail has faded, then waits its 1 s again. The
  head's wavering glow stays.
- **Pink.** Its stylesheet (`FLY_CSS`) is `branding@1`'s `v1/branding.css` followed by
  `fly1/fly.css`, which fills the doubtful walk's dots, its side strands and its head with
  `var(--accent)` (light and dark). It is served at the same `/assets/branding.css`.

## 1.1.0: the wordmark's accented ending

`fly@1` **1.1.0** (2026-12-03) adds one optional `[hero]` field to `content/index.toml`:

```toml
[hero]
wordmark = "example"
wordmark_accent = ".test"
```

- **Drawn** right after the wordmark, inside the same element, in the accent:
  `<span class="wm">example<span class="wm-accent">.test</span></span>`, with
  `.brandrow .wm .wm-accent { color: var(--accent); }` in `fly1/fly.css` (light and dark, since
  `--accent` is). The text is HTML-escaped like every other field.
- **Absent, empty or blank** draws nothing new: the wordmark element is exactly as in 1.0.0.
  The stylesheet gains the one rule either way (so its `?v=` cache-buster and the template
  digest move with the version).
- **Not reused as text.** The wordmark appears only in the hero: the page title is
  `.pigeon/site.toml`'s `title`, and the mark's `alt` is empty (decorative), so there is no
  plain-text copy to extend.
- **`branding@1` refuses it** with a content problem
  (``content/index.toml:<line>: [hero] `wordmark_accent` is drawn only by fly@1: …``) rather
  than ignore it. Before 1.1.0 every template refused it as an unknown key, so `branding@1`'s
  behaviour is unchanged: it renders the same bytes for the content it accepted, still 1.1.0
  with the same digest. An empty value is accepted and ignored.
- **Versioned** as `docs/plans/versioning.md` says: a minor (an addition that keeps every
  1.0.0 page working), `FLY_VERSION = "1.1.0"`, a `FLY_CHANGELOG` entry, and the new digest
  pinned in `fly_template_dispatched_versioned_and_pinned`. Like `landing@1`'s 1.1.0, the build
  carries only the newest `fly@1`, so `^1` pins (or none) take 1.1.0; an exact `=1.0.0` pin
  would be held. Smoke: `fly_template_wordmark_accent` (absent, empty, set, escaped, and
  `branding@1`'s refusal).

## 1.2.0: the closing's note

`fly@1` **1.2.0** (2026-12-03) adds one optional `[closing]` field to `content/index.toml`:

```toml
[closing]
title = "Write"
text = "Say hello."
note = "Usually answered within a day, often sooner."
contact = { label = "Email", email = "name@example.test" }
```

- **Drawn** after the email button, in the same row: the button, a separator `•`
  (`aria-hidden`), then the note in the muted colour, HTML-escaped like every other field:
  `<div class="mailrow"><a class="btn mail" …>…</a><span class="mailsep" aria-hidden="true">•</span><span class="mailnote">…</span></div>`.
  Without a `contact`, the row holds the note alone, with no `•`.
- **Wraps without script.** `fly1/fly.css` makes `.mailrow` a flex row
  (`flex-wrap: wrap; align-items: center; gap: 6px 8px`) and an inline-size container
  (`width: 100%`); a container query, `@container (max-width: 460px)`, hides the `•` and gives
  the note `flex-basis: 100%`, so a narrow row puts the note on its own line under the button
  with no dangling bullet. 460px is tuned so that the desktop closing card beside the story
  (a row of about 463px) keeps a short button such as `Email name@example.test` and a note of
  about 45 characters on one line (they need about 459px in Inter); a much longer note can still
  wrap above 460px with the `•` at the end of the first line. The closing alone (no story) draws
  the row under the heading and text, at the card's full width.
- **Absent, empty or blank** draws nothing new: the closing's markup is exactly as in 1.1.0.
  The stylesheet gains the rules either way (so its `?v=` cache-buster and the template digest
  move with the version).
- **`branding@1` refuses it** with a content problem
  (``content/index.toml:<line>: [closing] `note` is drawn only by fly@1: …``, the line of the
  `note` inside `[closing]`, not `[familiar]`'s), as it refused the unknown key before, so its
  pages and digest are unchanged. An empty value is accepted and ignored.
- **Versioned** as a minor: `FLY_VERSION = "1.2.0"`, a `FLY_CHANGELOG` entry, and the new digest
  pinned in `fly_template_dispatched_versioned_and_pinned`; `^1` pins (or none) take 1.2.0, an
  exact `=1.1.0` pin would be held. Smoke: `fly_template_closing_note` (absent, blank, set,
  escaped, the stylesheet's rules, and `branding@1`'s refusal with its line).

## How it is built

- **In `pigeon-branding`** (`src/branding`), so `ci/workers.toml` (`src/branding/*` in the sites
  lane) needs no change. The crate carries two families (`Family::Branding`, `Family::Fly`), each
  with its own templates (`TEMPLATES`, `FLY_TEMPLATES`), changelog (`CHANGELOG`,
  `FLY_CHANGELOG`) and digest (`digest()`, `fly_digest()`); `site.toml`'s prefix (`branding@`,
  `fly@`) picks the family, its major the version, as `docs/plans/versioning.md` says.
- **pigeon-sites:** `Template::Fly` in the dispatch (`templates.rs`; `fly@…` is its own
  template, rendered by `pigeon_branding`), a `fly` component (`versions.rs`, so an instance can
  pin `fly`), and the `fly` pin in `site_deploy` (`deploy.rs`).
- **Home publishing is unchanged:** the home instance's apex still publishes only `landing@1` or
  `branding@1` (`HOME_TEMPLATES`, `record.rs`, `home_site.rs`). `fly@1` is for linked instances.
- **Smoke:** `fly_template_renders_only_wandering_walks_in_the_accent` (no calm walk, the same
  doubtful paths, the timing, the pink rules, everything else the same, no script),
  `fly_template_dispatched_versioned_and_pinned` (problems, the pinned `fly@1` digest, the
  component's rules, dispatch and pin, home still refuses it) and
  `branding_template_output_unchanged_by_fly` (`branding@1`'s pages pinned byte for byte).
- **Preview:** `cargo run -p pigeon-capabilities --example branding --target
  x86_64-unknown-linux-gnu -- site <out> [commit] --as fly@1` renders `site/` as if it named
  `fly@1`.

## `branding@1` is deprecated

`branding@1` is deprecated in favour of `fly@1`: new sites should name `fly@1`. Nothing about it
changes: no new version (it stays 1.1.0), the same digest, the same bytes for the same content
and commit. pigeon.dev keeps it until its record and private source are moved, which is the
person's change (`instance_propose` with the passkey) and not part of this work. It is dropped
only when no record names or pins it.

## Remaining steps (the person's)

1. Land `claude/fly-template` (sites lane; no `ci/` or policy change). It deploys pigeon-sites.
2. `site_deploy {instance: "tenant-a"}` once its repository names `template = "fly@1"`.
