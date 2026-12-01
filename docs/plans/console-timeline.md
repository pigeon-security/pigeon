# The console as one timeline

Status: **built** (2026-12-01). Phases 0 to 7 landed on main; phase 8, the retirement of the
views the timeline replaced, is on `claude/timeline-retire`.

Design: the mock-up made in a session, "Pigeon unified timeline"
(https://claude.ai/artifact/LjtgfkVvuQfLC1YSnfxWxh), a working draft built from live reads of
1 Dec 2026. Once this plan exists it wins where the two differ ([README](README.md)).

## Goal

The console's home becomes one timeline of everything pigeon did for the person: what waits for
them pinned at the top, a summary of cost and activity over a chosen range, and below it every
site release, ingest run, landing, agent run and approval, newest first, in threads that open in
place. The pages that are not shaped by time move into one settings sheet per space, organised by
a few capability areas instead of one switch per component.

It replaces, as navigation: Inbox, Jobs (Ingest), CI › Jobs, Sessions › Live, Cost and
Site › Deployments. It builds on [console-redesign.md](console-redesign.md) (one read path, one
write path, `console_manifest`), [jobs-unified.md](jobs-unified.md) (`jobs_list`),
[capability-scoping.md](capability-scoping.md) and [capability-options.md](capability-options.md)
(the settings drawers). The site template [timeline.md](timeline.md) (`pigeon-timeline`) is a
different thing: a static page from a data file. The console timeline borrows its look (spine,
dots, pill keys), not its code.

## Decisions

| Id | Decision |
| --- | --- |
| T1 | "Space" is display wording for an instance, in the console and the iOS app. The record, tool names (`instance_apply`, `instances_list`), op names and URLs keep "instance"; nothing migrates. |
| T2 | Four groups, used by the timeline, its filters, the activity chart and the cost chart: **Sites** (site releases), **Data** (ingest runs), **Platform** (landings with their CI jobs; agent runs), **Approvals** (decided approvals). |
| T3 | Threads fold on the server: an ingest continuation or pick-up into the run it continues, CI jobs into their landing, executors into their planner, and the approval that started a run into that run. |
| T4 | Newest first. Pending approvals and live work are pinned in **Needs you**, not placed on the spine. |
| T5 | A range switch (1 day, 7 days, 31 days, All time; 7 days by default, remembered per browser) drives the summary, the group counts and the timeline. |
| T6 | Each group's pill switches it on or off; **Only** shows that group alone and becomes **All** while it does. Remembered per browser. |
| T7 | Cards are one line until opened; opening shows the thread's rows, facts and actions in place. No side panel. |
| T8 | The space switcher is on the right of the top bar and opens on **All spaces**: one merged timeline, narrowed by the switcher (`o` opens it). |
| T9 | Cost is shown by group, Sites, Data and Platform, in three distinct colours (light and dark). Daily cost history is stored by pigeon, so 31 days and All time are real (see phase 1). |
| T10 | Settings is one sheet per space. Sidebar: the space's name, **Access** (people, passkeys, apps), then a **Capabilities** heading with **Overview** and one tab per area that is on. |
| T11 | Capabilities are presented as areas: **Site** (publishing, passkey visitors, redirects), **Data** (buckets, ingest, email, DigitalOcean), **Code** (source, CI), and **Platform** on the home space only, with no switch (sections **Keys & tokens**: secrets, tokens, federation peers; **Agents**: models; **Spaces**: records and endpoints). Components, versions and pins are unchanged underneath: an area is a grouping in `console_manifest`, and its Enable or Disable is one record change across its parts, approved once. |
| T12 | In an area page a part that is off shows only its name, **Off** and **Enable**. An area that is entirely off opens from Overview as a preview with one Enable. |
| T13 | Not switches any more: the job audit (always on with ingest), Metrics (on for any space with a Worker; shown on Overview), a linked space's own Secrets Store (an account setting), federation (under Platform). Architecture is a link. |
| T14 | Email forwarding is shown and edited in Data › Mail: default destination, scope (listed addresses, or all mail with catch-all), per-address destinations; edits wait for one **Save with passkey**. Overview's facts line says where mail forwards. |
| T15 | The footer is the space's site footer (`branding@1`'s, on pigeon.dev). |

## Phases

| Phase | What | Depends on |
| --- | --- | --- |
| 0 | This plan. Console fixtures in the shape of the new reads, with made-up data. | |
| 1 | Server: `timeline_list` and `timeline_summary`, the gaps below, stored cost history | 0 |
| 2 | Console: the timeline as home | 1 |
| 3 | Top bar, space switcher, "space" wording, footer | 0 (alongside 2) |
| 4 | Settings sheet: Access, Overview, areas in `console_manifest`, area pages | 0 (alongside 1) |
| 5 | Defaults that stop being switches | 4 |
| 6 | Email forwarding | 4 |
| 7 | iOS: timeline home and settings sheet from the same reads | 2, 4 |
| 8 | Retire the replaced views | all |

### 1. Server

- `timeline_list {instance?, from, to, groups?, q?, cursor}`: one newest-first, paged list across
  the four groups, threads folded (T3), each row with its group, kind, state, times, cost and
  facts. Without `instance`, every space the person is a member of (viewer or above).
- `timeline_summary {instance?, range}` (`1d`, `7d`, `31d`, `all`): per group, the spans and
  events the activity chart draws; daily cost by Sites, Data and Platform.
- Both are read-only ops on the `/app/op` allowlist (`console/web/ops.rs`), bound per space like
  every instance op, and reachable by the iOS app's bearer.
- Adapters: `jobs_list` (Data), `land_list` and `ci_jobs` (Platform), `ai_agents_status`
  (Platform), `approvals_list` (Approvals and Needs you), `site_releases` (Sites), `cost_daily`
  and the runs' `estimated_usd` (cost).
- Gaps, each needed before its group is right:
  - `site_releases` has no publish time: add `published_at` (and who published).
  - `approvals_list` keeps decided approvals for one day: keep 31 days.
  - `land_list` has no start time: add `created_at`.
  - A CI job names its landing only in `task`: add a `landing` field.
- Cost history: `cost_daily` already keeps closed days in the Directory, one key per month
  (`src/capabilities/src/cost.rs`), but only when it is read, and a read on 1 Dec answered
  `stored_from: null`. Find why nothing was kept; write each closed day on a daily schedule, not
  on reads; add `31d`; add each space's run estimates by day and the split by group. Model cost
  needs `ANTHROPIC_ADMIN_KEY`; until it is set, the Platform figure leaves model cost out.

### 2. Console: the timeline as home

Needs you (pending approvals with their diff and Approve with passkey; live work); Summary (range
switch, cost chart, activity chart, click a bar to open its card); the group pills with Only and
search; the spine of compact threaded cards. Card actions use the existing write path:
`approval-approve`, `approval-deny`, `run-stop`, the ingest plan write, cancelling a landing,
`site-rollback`. The replaced areas redirect in one hop (P12 in console-redesign.md).

### 3. Top bar and wording

The pigeon mark; Settings and the space switcher on the right, with a badge for what waits;
"space" in every console and iOS string (T1); the footer (T15).

### 4. Settings sheet

`console_manifest` gains areas (T11): each area's id, title and parts (the capabilities it
covers, each with its state). Data only (P16). Overview lists the areas with their parts as tags
and one Enable or Disable each; area pages lay out the existing drawers (`views/options.js`) by
part (T12). Access holds people, passkeys and apps.

### 5. Defaults

The audit bucket is planned with Data when ingest is on (`instance_plan` step), and spaces with
ingest but no `jobs.audit_bucket` get one. Metrics follows the Worker. The Secrets Store
placement moves to the linked account's settings; federation shows under Platform.

### 6. Email forwarding

The forwarding panel over `data_email_forward_set` and `data_email_address_set`; a console write
that sends several forwarding changes under one passkey; `data_email_status` reports whether each
destination is verified.

### 7. iOS

The app's home becomes the timeline (four groups, range, Only), and its settings the same sheet,
from the same reads. Ships through `ios-check` and a release.

### 8. Retire

Delete the Inbox, Jobs/Ingest, CI › Jobs, Sessions › Live, Cost and Site › Deployments views and
their areas, keeping their redirects; extend `console_decommissioned`; update
console-redesign.md and jobs-unified.md.

Done on `claude/timeline-retire`:

- Areas: `inbox`, `ci`, `jobs` and `cost` left `console::sections::AREAS` (now 11, the keys
  `i`, `k`, `j`, `c` with them; `Group::Top` went with Inbox); `ingest` was already gone. No
  capability declares a view there: publishing declares Site › Sites only, CI and the jobs
  producers (jobs, data-ingest, digitalocean) none, observability Metrics only (no Cost), and
  ai-agents Sessions › Compare only. `console_manifest` also drops Sessions › Live when a
  Worker built before this change still sends it. `inbox.count` stays: it is the badge of what
  waits. `jobs::VIEWS` in `jobs.rs` is no longer referenced (that file was another builder's in
  this change); delete it with that file's next change.
- Web: the Inbox renderer (`views.js` keeps `inboxItems` and `planLines`, which the timeline's
  Needs you draws through `pigeonShell.lib`, and Instances › All instances), CI › Jobs and
  Jobs › Runs (`views/data.js`), Sessions › Live and Cost (`views/sessions.js` keeps Compare),
  Site › Deployments (`views/site.js`; its Publish moved to Site › Sites, since nothing else
  publishes from the console), the shell's `ingest` → Jobs preset, the retired areas' icons,
  their CSS (job run columns, stage timings, headline figures) and fixtures (`cost_daily*`,
  `ai_agents_status`, `land_list`, `ci_status`, `jobs_get*`). The shell no longer reads
  `cost_daily`, `ai_agents_status`, `land_list`, `ci_status` or `jobs_get`, nor writes
  `run-note` or `run-extend`.
- Kept, and why: Sessions › Compare (the timeline does not compare models by cost and
  outcome, and nothing else does; it links to Platform › Models), now Sessions' only view;
  Metrics (not replaced by the timeline). A pinned landing that waits for the person now offers **Approve landing**
  on its card (`land-approve`, from `app_inbox`'s landings): the Inbox was the only place that
  approved a landing. Every tool read stays on `/app/op`'s `READS`, because that list is also
  what a viewer may read (`membership::tool_need`) and the timeline reads those tools as the
  person; only the console's own `app_ingest_runs` (Ingest › Runs, read by nothing) went.
  `land_list` and `jobs_list` take `since` there, which the timeline passes. The write routes
  (`run-note`, `run-extend`, `land-approve`, `site-deploy`) stay on the server.
- Redirects, one 302 each, on the server (`page::bookmark`, `sections::RETIRED`) and in the
  shell (`RETIRED` in `shell.js`, for links followed inside the page): `/app/<id>/inbox…`,
  `/app/<id>/jobs…`, `/app/<id>/ingest…`, `/app/<id>/ci…`, `/app/<id>/cost…`,
  `/app/<id>/sessions/live` and `/app/<id>/site/deployments` → `/app/<id>`, that space's
  timeline (an old id renamed to its new one in the same hop; an id that cannot be carried, to
  `/app`). The first console's bookmarks `/approvals`, `/cost`, `/gateways` and
  `/app?tab=approvals|cost|sessions` → `/app` (with `instance=`, `/app/<id>`);
  `/app?tab=sessions&subtab=compare` → Sessions › Compare.
- iOS: `InboxScreen`, `JobsScreen`, `CIScreen` and `CostScreen` deleted; `SessionsScreen` keeps
  Compare only, which is now an ordinary area in the tab bar or More; More's "Earlier views"
  went; Site's Deployments view went, with Publish moved to Sites; `AreaSymbol` lost `inbox`,
  `ci`, `jobs`, `cost`; `TimelineNavigation.retired` hides those areas if an older server still
  sends them; `DiffLine.plan` (only the Inbox drew linked plans) went. Ships with `ios-check`
  and a release.
- Tests: `console_decommissioned` checks each retired area, view, renderer, file and fixture
  stays gone and each old URL is exactly one redirect to a console page of the timeline; the
  manifest, icon, jobs and decommission tests follow.

## Log

- 2026-12-01: planned from the mock-up's 19 revisions with the person. Decided: spine only,
  threads and compact cards, All spaces by default, areas Site, Data, Code and Platform, Email
  under Data, Platform as one area with **Keys & tokens**, audit always on, cost history stored.
- 2026-12-01: phase 8 on `claude/timeline-retire`, after the person confirmed the timeline
  console works: Inbox, Jobs (Ingest), CI › Jobs, Sessions › Live, Cost and Site › Deployments
  removed from the web console, the server's areas and views, and the iOS app; their URLs
  redirect to the space's timeline in one hop (phase 8 above). Departures: Publish moved to
  Site › Sites and Approve landing to the timeline's landing card, since nothing else offered
  them; the tool reads stay on `/app/op` for viewers.

## Contracts

Fixed in phase 0 so that the slices below build in parallel without editing the same files.
Field names are exact. The made-up answers in `console/web/fixtures/timeline_list.json` and
`timeline_summary.json` follow them.

### `timeline_list`

Arguments: `{instance?, from_ms, to_ms, groups?, q?, cursor?, limit?}`; `groups` is a list of
`"sites" | "data" | "platform" | "appr"`; `limit` is 1..100, 50 by default.

```text
{
  from_ms, to_ms,
  instances: [id],
  pinned: [Row],          // only when `cursor` is absent: live work and pending approvals
  rows: [Row],
  cursor: string | null,
  unavailable: [{source, why}]
}

Row = {
  id: "<kind>:<source id>",
  group: "sites" | "data" | "platform" | "appr",
  kind: "release" | "ingest" | "landing" | "ci_job" | "agent_run" | "approval",
  instance,
  title,
  subtitle: string | null,
  state,                  // the source's state, verbatim
  tone: "ok" | "bad" | "warn" | "run" | "stop",
  started_ms,
  ended_ms: int | null,
  at_ms,                  // the newest time in the thread; the sort key, descending
  usd: number | null,
  by: string | null,
  facts: [[label, value]],
  children: [Row],        // the folded thread, oldest first
  approved_by: Row | null,
  actions: [{action, target, change | null, label}],
                          // action: "approval-approve" | "approval-deny" | "run-stop" |
                          //   "land-cancel" | "site-rollback" | "data-ingest-plan"
  links: {release?, run?, landing?, approval?, commit?}
}
```

### `timeline_summary`

Arguments: `{instance?, range}`; `range` is `"1d" | "7d" | "31d" | "all"`.

```text
{
  range, from_ms, to_ms,
  days: ["YYYY-MM-DD"],
  groups: {
    sites | data | platform | appr: {
      count,
      spans: [{id, start_ms, end_ms | null, tone}],
      events: [{id, at_ms, tone}]
    }
  },
  cost: {
    total,
    stored_from: "YYYY-MM-DD" | null,
    by_group: { sites | data | platform: { total, by_day: {day: usd} } },
    model_cost: "included" | "excluded",
    per_space: bool
  },
  unavailable: [{source, why}]
}
```

### `console_manifest`: `capability_areas`

A new top-level key; the existing `areas` array is unchanged.

```text
capability_areas: [{
  id: "site" | "data" | "code" | "platform",
  title,
  home_only: bool,
  switchable: bool,
  state: "on" | "off" | "partial",
  sections: [{
    title: string | null,
    parts: [{name, title, on: bool, can_enable: bool}]   // name: a capability_options name
  }]
}]
```

| Area | Parts |
| --- | --- |
| Site | `publishing`, `site_passkeys`, `redirects` |
| Data | `data`, `data-ingest`, `data-email`, `digitalocean` |
| Code | `source`, `ci` |
| Platform (home only, `switchable: false`) | **Keys & tokens**: `secrets`, `proxy`, `mcp-federation`; **Agents**: `models`, `ai-agents`; **Spaces**: `instances`, `cloud` |

`jobs` and `observability` are not parts (T13). Checked against `catalogue.rs` at phase 0: every
name above is a real capability name, so none was corrected. Two catalogue entries are in no
area yet: `data-read` (reading external storage, under Data's store) and `data-ingest-email`
(historical mail import, requires `data`); slice D decides whether they become Data parts. The
platform entry `multi-instance` is the hosted side of `instances` and is not a separate part.

### New reads and a write

- `app_area_plan {instance, area, on: bool}` →
  `{instance, version, record: "<json text>", digest, diff: [{op, text}]}`. The client then
  writes `instance-put` with target `"<instance>"` and change `{record, digest}`.
- `app_email_forward_plan {instance, changes: [{local?, to: string | null, scope?: "listed" |
  "all", remove?: bool, add?: bool}]}` → the same shape as `app_area_plan`.
- `app_site_footer {instance}` → `{text, alternate | null, link: {title, url} | null}`, or null.
- `data_email_status` gains `forward.destinations: [{email, verified: bool}]`.
- Write `land-cancel`: target `"<landing id>"`, change `{}`; runs the tool `land_cancel {id}`
  through MCP's policy gate; destructive; the iOS app may make it by bearer.

### Producer fields (slice A adds, slice B reads)

- `land_list` rows gain `created_at`, `finished_at`, `by`, `test_job`, and the tool an optional
  `since` argument.
- `ci_jobs` rows gain `landing: string | null`, parsed from a task `land <id> …`.
- `site_releases` rows gain `published_at: int | null` and `published_by: string | null`, from a
  sidecar `activate` writes, not from the provenance, so release ids do not change.
- `approvals::decided_for(env, person, since_ms)` →
  `[{id, kind, subject, instance, state: "approved" | "used" | "denied" | "expired", tool,
  status, summary, error, decided_ms, run: string | null}]`, kept 31 days.
- `cost_daily` accepts `"31d"` and adds `groups: {sites | data | platform: {total, by_day}}`;
  stored day records gain `runs: {instance: usd}`. Cost groups: CI Containers, the model
  gateway, Workers AI and the other platform lines → Platform; Workers and R2 serving sites →
  Sites; run estimates → Data.

### Routes (slice C)

- `/app`: the All spaces timeline. `/app/<id>`: that space's timeline.
- `/app/<id>/settings/<tab>`: the settings sheet, rendered through a `shell.page("settings", …)`
  hook that slice D's `views/settings.js` registers.
- No new `AREAS` ids. Old area URLs keep working in this change; nothing in `BOOKMARKS` or
  `OLD_TABS` changes. (Phase 8 later retired the replaced areas and redirected their URLs.)

### Slice ownership

| Slice | Owns |
| --- | --- |
| A | `cost.rs`, `src/platform/src/lib.rs`, `users.rs`, `approvals.rs`, `land.rs`, `land/digest.rs`, `src/ci/src/scheduler.rs`, `core/src/site_publish.rs` and the `activate` call sites, `observability.rs` |
| B | `timeline.rs`, the details of `land-cancel` in `write.rs`, `tests/smoke/timeline.rs`, the `timeline_*` fixtures |
| C | `shell.js`, `shell.css`, `views.js`, `views/timeline.js`, `page.rs`, wording in `data.js`, `sessions.js`, `site.js` and `platform.js`, `tests/smoke/console.rs` (but B's one ops test) |
| D | `console/areas.rs`, `instances/manifest.rs`, `email.rs`, `jobs_audit.rs`, `instances/data_plan.rs`, `catalogue.rs`, `views/settings.js`, `views/capabilities.js`, `views/options.js`, `views/access.js`, the `console_manifest.*` and `capability_options.*` fixtures, `tests/smoke/settings.rs`, `tests/smoke/options.rs` |
| E | `ios/**` |

Phase 0's scaffold (one commit) puts the stubs and list entries in place: the two tools in
`timeline.rs`, registered by the console capability and in `membership::OWN_TOOLS`; the five
reads on `/app/op` and in the shell's `READS`; `land-cancel` built; `views/timeline.js` and
`views/settings.js` loaded and empty; `console/areas.rs` answering "not built yet"; the two
fixtures; and one test each in `tests/smoke/timeline.rs` and `tests/smoke/settings.rs`.
