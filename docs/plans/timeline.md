# The timeline: a reusable renderer and the `timeline@1` template

Status: **phases 1 and 2 built** on `claude/clever-bardeen-ofc39d` (2026-11-29), not landed.
Phase 2 is `blog@2` with a timeline home page ([blog.md](blog.md#blog2-a-hero-and-a-timeline-home-page)),
on the API below. Nothing here changes a live site: no site names `timeline@1` or `blog@2` yet,
and `blog@1` renders as before.

## Goal

A blog's home page as one vertical timeline: the posts on a spine of years and months, with the
other threads of a life (names used, places lived) as bars beside it. A design mock-up exists as
a working draft; this plan is what is built from it.

- The timeline is generic, its own crate (`pigeon-timeline`): it draws tracks of events, spans
  and groups of spans, and knows nothing about blogs, names or places.
- `timeline@1` is a template of its own: a site of one timeline, from
  `content/timeline.toml`.
- `blog@2` embeds it on the home page (phase 2), with the posts as an events track.

Hard lines:
- No new policy rules and no new heavy dependencies (`serde`, `toml`, `sha2` only).
- Tests only in the smoke suite, which stays under 60 s.
- Every fixture, example and test uses made-up data. The mock-up's personal data never enters
  the repository.

## Decisions

### 1. The data model

A timeline is a list of tracks. Each track has an `id` (lowercase letters, digits, `-`; it names
the track in the HTML and in a viewer's remembered switches), a `label`, a `kind`, a `colour` and
a `toggle`.

- **Dates** are strings, `"YYYY"`, `"YYYY-MM"` or `"YYYY-MM-DD"`, so a date keeps the precision
  it was written with. TOML has no year-month type.
- **Spans** have `from` and `to`. `to` is the month the next thing began: exclusive
  (`to = "2016-01"` ends with December 2015), and the next span's `from` may equal it. No `from`:
  since the start of the timeline. No `to`: ongoing (shown as `– now`).
- **Kinds.**
  - `events`: points (`title`, `date`, optional `href`), listed beside the spine in their month,
    newest first; an event dated by its year alone is listed under the year's marker.
  - `spans`: bars (`label`, optional `sublabel`, `from`, `to`) in a side column.
  - `groups`: spans that contain spans (`[[track.group.span]]`, within the group's dates, one
    after another). A group with children is outlined dashed in its track's colour, and the
    time its children leave uncovered is hatched (diagonal lines tinted with the track's
    colour, visible in light and dark); a group without children is a plain card (a solid
    neutral border, no hatching). A group may name a `gap_label`: what fills that uncovered
    time; its footer then names it. The track may name
    `group_label` (shown small at every group's foot, in the track's colour when the group has
    children, muted when it has none, e.g. "Legal name") and `child_label` (shown small, muted,
    under each child's name and dates, e.g. "Common name"); without them nothing extra shows. A
    sublabel or gap label that says the same as `group_label` is not repeated. A child
    inherits its group's `hide_month` (its inherited dates and its own show years only).
  - Nesting: a `spans` track with `inside = "<groups track id>"` shares that track's column:
    the groups' children take the left half, the nested bars the right half, each going full
    width while the other track is hidden. Nested bars run continuously across group edges and
    beneath the group footers; a bar's label moves below a footer that would cover it.
- **Colour roles** map to the console's r5 tokens: `accent`, `orange` (warn), `green` (ok),
  `blue` (info), `pink` (a timeline token; the console has none) and `grey` (muted). A month
  dot with more than one shown track in it is ink (`--tl-multi`), a colour no role uses. The
  mock-up used the accent for this; ink keeps it distinct from every role.
- **Toggles.** `fixed`: always shown, a label in the key, never a switch. `on` / `off`: a
  switch, shown or hidden at first (default `on`). A viewer's choice is remembered in
  `localStorage` (`tl:<id>`), only for switches, every access in `try`/`catch`.
- **Privacy per item.**
  - `hide_month = true`: the month (and day) place the item but are never printed; its dates
    show years. A month row that only such items mark has no label. The position still shows
    the order against its neighbours, and a month shared with a visible item is labelled.
  - `redact = "…"`: that text is drawn as a bar (with "redacted" for screen readers) wherever
    the item shows it (label, sublabel, gap label, title attribute) and is absent from the HTML.
    The check is on the output: when the text appears anywhere in the rendered timeline (another
    item names it), the timeline is refused. It must occur in the item and never in its `href`.
    Problem messages leave it out too. The bar has a fixed width, so it does not give away the
    text's length.
  - **How the check reads a page** (`redact::leaks`): the page's text with tags dropped and
    entities decoded (so `Bo <b>Q</b>` reads `Bo Q`), the attributes that carry content
    (`title`, `alt`, `aria-label`, `content`, `href`, `src`, `data-typed`, not `class`, ids or
    styles), and the JSON-escaped form (`Bo \"Q\"` in JSON-LD or a manifest), matching whole
    words only (`Al` does not match `Always`). A redaction that is the page's own words (a
    month, "Always shown") is refused with a message saying so. **Its limit:** it is a text
    search. A text written differently (another case, entities other than HTML's and JSON's,
    look-alike characters, a word split inside by markup and spaces, an image of it) is not
    found. `timeline@1` runs it over its one page (and its 404, sitemap and robots) for the
    redacted text itself.
  - **Where `blog@2` checks it.** On the home page, where the timeline is drawn, the redacted
    text itself may appear nowhere (text, attributes, JSON-LD). Every other file the blog
    generates (posts, pages, feed, sitemap, manifest, tags, aliases) is checked, the same way,
    for the item's text as written that holds the redaction (its title, label or sublabel, such
    as `Quinn Doe` for `redact = "Quinn"`), not for the fragment alone: a post quoting another
    `Quinn` renders, one naming `Quinn Doe` is refused with the post's path. The limit: away
    from the home page, the fragment in another context (`Q. Doe`, `Quinn D.`) is not found.
- **Dates built in code** are checked as the file's are (month 1 to 12, real days, years 1 to
  9999), and a timeline may span at most 200 years (each year is a row). `render_fragment`
  never panics on an unchecked timeline: a bad month prints as `?`, and a timeline with nothing
  dated is an empty grid.

Example (`content/timeline.toml`, a fictional car):

```toml
[[track]]
id = "service"
label = "Service"
kind = "events"
colour = "green"
toggle = "fixed"

  [[track.event]]
  title = "Timing belt and water pump"
  date = "2024-05-14"
  href = "/notes/timing-belt"

[[track]]
id = "keepers"
label = "Keepers"
kind = "groups"
colour = "pink"
toggle = "fixed"

  [[track.group]]
  label = "Robin Sample"
  from = "2020-03"
  gap_label = "Driven by the keeper"

    [[track.group.span]]
    label = "Lent to Sam Placeholder"
    from = "2022-06"
    to = "2023-02"

  [[track.group]]
  label = "Quillon Doe"
  from = "2016-11"
  to = "2020-03"
  hide_month = true
  redact = "Quillon"

[[track]]
id = "garages"
label = "Garages"
kind = "spans"
colour = "blue"
toggle = "off"
inside = "keepers"

  [[track.span]]
  label = "Mill Lane lock-up"
  sublabel = "Exampleton"
  from = "2016-11"
  to = "2021-01"
```

Refused, each with its file and line and how to fix it: unknown keys, bad dates (`2024-13`,
`2017-02-30`, `21-08-20`), unknown kinds, colours and toggles, overlapping spans in one track
(groups, a spans track's bars, a group's children), a span that ends before it begins, a child
outside its group, `inside` naming no groups track (or two tracks inside one), duplicate ids,
unsafe links, a timeline with nothing dated, and redactions as above.

### 2. The rows (computed in Rust)

- Every year from the earliest date (any `from`, `to` or event) to the latest is a row, its
  marker; an empty year is just its marker.
- Below a year's marker, a row per month of that year in which something starts or an event
  falls, newest first. An end alone makes no row. Nothing else makes a row.
- A month shows only while something shown marks it: a month only hidden tracks mark (a track
  `off` by default, or switched off) takes no room and shows no dot (`tl-off`), and comes back
  when its track is switched on. Without the script, each track's default decides. Every year's
  marker is always shown.
- Rows are ordered by position: month `m` at `4m`, a year's marker just above its December. An
  item covers the rows from `4 × from` up to (not including) `4 × to`, so its rows are
  contiguous, and a year-only `from` covers that whole year.
- Each month's dot takes the colour of the shown tracks with something in it (an event, or
  something that starts), ink for more than one, hollow for none. The row lists its tracks
  (`data-tracks`, and apart, those with events, `data-ev`, and with side starts, `data-side`)
  so the switches repaint it.
- A month's short line points to what it holds: right to its shown events (`tl-to-ev`), left
  from the dot, under the item that starts there, to its shown side starts (`tl-to-side`, a
  place move or a name change with no event that month); a month with both has both. The left
  line reaches the next column only, so a start two columns away is not tied to its dot.
- Spans start on the dot of the month they began and end on the dot of the month they hand over
  to (their `to`, when it has a row). A child hands over only within its group.
- A span too short for its whole label (measured, below any group footer drawn over it)
  collapses to one line, its full text in `title`. In the HTML a span covering one row starts
  collapsed; the script decides by pixels.

### 3. The output

- **HTML** (`render_fragment`): one `<section class="tl">` with the key and a CSS grid whose
  columns are the side columns (one per groups track or standalone spans track, in track order;
  a nested track shares its group's), the spine and the events. Every element names its grid row
  and column inline, so the page reads correctly, in order and in colour, with no script. Hidden
  tracks' elements carry `hidden`; switches start `disabled` and the script enables them.
- **The document order is the phone order**: each row's marker and events, then what starts in
  that row. On a phone (≤ 860px) the grid becomes one column: side items are cards in date
  order between the events, with no grounds or rails.
- **CSS** (`CSS`, 10.5 KB): its own `--tl-*` tokens on `.tl` (the console's r5 values, light and
  dark), so it renders the same in any host page, which may override them.
- **JS** (`JS`, under 5 KB, the smoke suite checks): pixel alignment of bars to dots, side-column
  width fitting (each column as wide as its widest shown label, twice that for shared halves),
  the switches (repainting dots, months left out and their lines), labels kept clear of group
  footers, and re-alignment on resize and when fonts load. Nothing else.

### 4. `timeline@1`

A repository with `.pigeon/site.toml`:

```toml
template = "timeline@1"

[site]
title = "The Wren"
description = "A car's life."
intro = "Every keeper, garage and service."   # optional

[[links]]                                        # optional, the footer
title = "Source"
link = "https://example.org/wren"
```

and `content/timeline.toml` renders `/index.html`, `/404.html`, `/robots.txt`, `/sitemap.xml`,
`/assets/pigeon.css` (the apex's stylesheet, as `landing@1` serves it), `/assets/timeline.css`,
`/assets/timeline.js` and the two icons. `static/` is served as it is; a static file at a
generated path is refused. Versions, changelog, pin (`pins.timeline` in the instance record),
template digest (over every file it serves as it is, pinned in the smoke suite) and renderer
digest work as `blog` and `landing`'s do. `pigeon-sites` dispatches on `template = "timeline@…"`
(`Template::Timeline`) and declares the `timeline` component; `site_render` takes `timeline`
(the data file's text). Blog and landing dispatch is unchanged.

Unlike `landing@1`, a timeline page runs a script, so a timeline site must not share an origin
with the console.

### 5. The API `blog@2` uses (phase 2)

```rust
// Parse and check a data file (problems carry file and line):
pub fn pigeon_timeline::parse(file: &str, text: &str) -> Result<Timeline, Vec<Problem>>;
// Check a timeline built or extended in code (problems carry file; line when known):
pub fn pigeon_timeline::validate(file: &str, t: &Timeline) -> Vec<Problem>;
// Render it: the HTML to place, and the stylesheet and script to serve once per page.
pub fn pigeon_timeline::render_fragment(t: &Timeline) -> Fragment; // { html, css, js }
// The same, with the host page's own key (its `.tl-key[data-track]` run as the timeline's):
pub fn pigeon_timeline::render_fragment_with_key(t: &Timeline, key: &str) -> Fragment;
// Every redaction, with its item's line, the redacted text, and the item's texts as written
// that hold it, for the host to check its whole page (and its other pages):
pub fn pigeon_timeline::redactions(t: &Timeline) -> Vec<Redaction<'_>>; // { line, text, written }
```

The model types are public (`Timeline`, `Track`, `Items::{Events, Spans, Groups}`, `Event`,
`Span`, `Group`, `Date`, `Colour`, `Toggle`, `Redaction`). `blog@2` would:

1. read an optional data file (say `content/timeline.toml`) with `parse`;
2. push a `Track { id: "posts", kind: Items::Events(…), toggle: Toggle::Fixed, … }` built from
   its posts (title, date, `href` to the post);
3. call `validate` on the result (the posts can collide with a data track's id, or carry a
   redacted name), then `render_fragment`;
4. serve `Fragment::css` and `Fragment::js` as assets (or inline them) and place the HTML.
   `--tl-*` tokens can be set on `.tl` to follow the blog's look. Years are `<h2>`s.

`blog@2` is a new major: a site moves to it by changing `template`, so `blog@1` sites are
untouched.

## Phases

| Phase | What | Live change |
| --- | --- | --- |
| 1 | `pigeon-timeline` (model, rows, HTML, CSS, JS), `timeline@1`, dispatch in `pigeon-sites`, the `timeline` component, this plan. Smoke: `timeline_renders_rows_tracks_and_privacy`, `timeline_problems_name_file_and_line`, `timeline_template_renders_a_site`, `sites_template_dispatch_timeline` | `site_render` and `site_deploy` accept `timeline@1` |
| 2 | `blog@2`: the blog's home page as a timeline of its posts plus an optional data file, through the API above; `render_fragment_with_key` and `redactions` added for it. Smoke: `blog2_renders_hero_and_timeline`, `blog2_problems_name_file_and_line`, `blog2_redaction_scope` | none until a site names `blog@2` |

## Log

- 2026-11-29: matched to the approved design, seen rendering a blog@2 site: groups with
  children outlined dashed in their colour, their uncovered time hatched visibly in dark mode
  too (it was `--tl-hover`, near-invisible there); months only hidden tracks mark left out;
  month lines pointing left to side starts (the group footer's own tie line is gone); a short
  nested span's label kept clear of the group footer drawn over its top. Unreleased, so
  `timeline@1` stays 1.0.0 with its digest re-pinned (and blog@2's, which serves these files).
  Checked by rendering the fictional blog@2 site and the fictional car in headless Chromium at
  1280 and 400 px, light and dark, Places off and on, and without the script.

- 2026-11-29: phase 2 built (`blog@2`, see blog.md). The blog draws its own key, the mock-up's
  "Show on the timeline" row, through `render_fragment_with_key`; the timeline's stylesheet,
  script and `timeline@1` are unchanged. The blog sets `--tl-accent`, `--tl-orange` and
  `--tl-green` to its palette. Checked by rendering a fictional site in a headless browser at
  1280 and 400 px, light and dark.

- 2026-11-29: phase 1 built. Read: the mock-up (`renderTimeline`, `alignBars`, `fitNames`,
  `paintDots` and its timeline CSS), `pigeon-blog`, `pigeon-landing`, `pigeon-sites`' dispatch
  and versions, `ci/workers.toml`. Differences from the mock-up: rows, columns and colours are
  computed in Rust (the mock-up built them in the browser); the "more than one" dot is ink, not
  the accent; a hidden-month row has no label (the mock-up printed it); the redaction bar has a
  fixed width (the mock-up's showed the length); the switches' bar and the page header are
  simpler. Checked by rendering a fictional timeline in a headless browser at 1280 and 400 px,
  light and dark, with and without the script.
