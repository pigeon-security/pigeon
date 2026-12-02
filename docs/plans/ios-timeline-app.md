# The iOS app as the timeline, with approval cards

Status (2026-12-02): **phases 1–6 are on main. TestFlight 0.2.0 (54) is valid.** The tab shell
is gone. Keep the old server write routes for bearer clients until testers have the new build;
Apple finishing processing does not establish that testers have updated. Phase 7 is separate.

Design: the mock-up made in a session, "Pigeon iOS — spine redesign"
(https://claude.ai/artifact/42DcGQAFQ5egPpWx8kN3Y8): Home (the timeline), an approval card with a
failed check, a ready card with its passkey sheet, a landing opened in place, Activity (first
screen and full length), Spaces and settings, and the lock screen. Built from live reads of
2 Dec 2026 and the console's card fixture. Once this plan exists it wins where the two differ
([README](README.md)).

This plan carries out phase 6 of [console-approvals-home.md](console-approvals-home.md) (cards in
the app, the bearer aliases removed) and phase 7 of [console-timeline.md](console-timeline.md)
(the app's home as the timeline) together, and replaces the app's navigation from
[ios-app-redesign.md](ios-app-redesign.md) (tabs of areas from `console_manifest`). The platform
side of the app (OAuth, APNs, signing, release) stays as [ios.md](ios.md) says.

## Why

- The web console is now one timeline and one approval path; the app still has a tab bar of
  areas and writes through `/console/write/<action>/{begin,finish}`, which the web refuses for
  card actions (410, `write::gone_for_web`). The app cannot approve a card at all:
  `card-approve` is not `by_bearer`.
- The timeline reads have gaps the app would show more plainly than the web (found in the live
  reads of 2 Dec): an approval whose run failed is drawn `ok`; decided approvals are titled by
  tool or id ("Approved instance_apply", "Denied home-a"); errors carry account and
  database ids; a chain of approvals that each ask for the next (`next`) is one row each; when
  `jobs_list` or `site_releases` does not answer in 5 s, Data and Sites read as 0 while their cost
  is right; a landing's subtitle is cut mid-sentence.
- pigeon.dev (`branding@1`), the console and incumbent-a.example.test (`blog@2`, `timeline@1`) share one
  look (r5 tokens, the spine, dots, pill keys, the dotted ground); the app should too.

## Decisions

| Id | Decision |
| --- | --- |
| I1 | The app has no tab bar of areas. A floating glass bar holds **Timeline**, **Activity**, Search and Settings. Areas are reached from Settings (one sheet per space, T10). |
| I2 | **Timeline** is the console's timeline (`timeline_list`, `timeline_summary`): two hero tiles (what needs you, what runs), Needs you, the group pills, then the spine, newest first, threads opened in place (T7). The word "spine" stays internal; screens say Timeline. |
| I3 | Every change in the app is a card, made exactly as on the web: `/console/card/{propose,update,check,discard}` and `card-approve` by bearer. The A7 one-click actions keep their own write. |
| I4 | A card screen shows: state, kind, space and who approves; why; inputs; checks as a short spine (a dot per check, the failed one opened with the provider's code); the writes in order; steps; waits. Approve is enabled only in `ready`. |
| I5 | Approving is one sheet: what changes, a secret typed again (its SHA-256 must equal the checked one, A9), what the passkey signs (the digest), then the system passkey. Nothing secret is kept on the device. |
| I6 | Activity is its own screen: range, cost by group, what happened (a lane per group), approvals by outcome with the reasons approved work failed, landings by outcome, and the sources that did not answer. A group whose source did not answer is **incomplete**, never 0. |
| I7 | Colour: pink accent = needs you or running; a dot's colour = how a thing ended (ok, bad, stopped, running); a group's colour = what it is (Sites, Data, Platform, Approvals: the console's `--cost-*` and line-strong). One palette for groups everywhere (the app follows the console). |
| I8 | Type: the system fonts on iOS (SF Pro, SF Mono for times, ids and money), at the console's sizes; the tokens stay the asset catalog colours from `shell.css`. `Tokens.swift` and its drift check go (ios-app-redesign phase 4). |
| I9 | Glass only on the floating bar, sheets and toasts (A7 of ios-app-redesign); content is flat, radii 6 and 8, no shadows. The dotted ground frames the top of Timeline only. |
| I10 | Notifications open the card or thread they name; they never approve or deny (A6 of ios-app-redesign). A landing in progress may show as a Live Activity. |

## Phases

| Phase | What | Where | Depends on | Gate |
| --- | --- | --- | --- | --- |
| 0 | This plan; the mock-up; fixtures for the new reads | `docs/plans`, console fixtures | | |
| 1 | Server: cards by bearer, honest approval rows, incomplete groups, Activity breakdowns | `src/capabilities` | 0 | smoke |
| 2 | App foundation: floating bar, spine components, tokens, fonts | `ios/` | 0 | `ios-check` |
| 3 | Timeline home | `ios/` | 2 (1 for the honest rows) | `ios-check` |
| 4 | Cards in the app: read, check, approve, discard, propose | `ios/` | 1, 2 | `ios-check` |
| 5 | Activity | `ios/` | 1, 2 | `ios-check` |
| 6 | Spaces and settings sheet; Change… proposes cards; relink through a card | `ios/` | 4 | `ios-check` |
| 7 | Notifications and Live Activities | `ios/`, `src/capabilities` (APNs payloads) | 4; APNs on | `ios-check`; the person turns APNs on |
| 8 | Release and retire: TestFlight; delete the tab shell; drop the bearer aliases of card actions | `ios/`, `src/capabilities` | 3 to 6 in a release | `ios-release`, smoke |

Phases 1 and 2 run in parallel; 3, 4 and 5 run in parallel once 2 is in (each owns its screen
files); 6 and 7 follow 4.

### 1. Server

- `card-approve` by bearer: wrap its action in `app(…)` in `console/write.rs`, as the reads
  and the card steps already are (`Post::takes_bearer`). Check `app_cards` is on the bearer's
  `READS`.
- Decided approval rows (`timeline::decided_rows`): tone from the outcome (`status: failed` →
  `bad`, with the error as the subtitle), not from the decision; a title from the approval's
  summary or plan ("Apply the plan for tenant-a", as pending rows already have), never a bare
  tool name or id.
- Errors on rows: the first line, with account, database and other resource ids taken out, by
  the rule `connections::provider_refusal` set (status and the provider's code, never echoed
  ids).
- Fold an approval's `next` chain into one thread, like executors into their planner (T3).
- `timeline_summary`: `incomplete: [group]` from `unavailable`, so a client draws "didn't
  answer" instead of 0; and per group a `breakdown`: counts by outcome, by space, by tool or
  kind, and the top failure reasons (normalised, with counts), for Activity (I6). Kept small:
  at most 8 of each.
- A row's subtitle is cut at a word with "…", never mid-word (the `rebase_refused` landing).
- Fixtures: `timeline_summary.json` with `incomplete` and `breakdown`; a decided approval that
  failed. Smoke scenarios in `tests/smoke/` for each rule above, and `card-approve` refused
  without a passkey by bearer as from the web.

### 2. App foundation

- `AppShell` with the floating bar (I1): Timeline, Activity, Search, Settings, on iOS 26 glass,
  `.regularMaterial` on 18. Search searches the timeline (`q`).
- `Design/Spine.swift`: the rail, the day marker (14 pt hollow), the dot (8 pt, tone colour), a
  row with time column and card; `StatusChip` (Ready, Check failed, Landed…); `HeroTile`;
  `GroupPill` (on, off, Only, incomplete).
- `Theme`: the group colours (`cost-sites`, `cost-data`, `cost-platform`) and the tones from
  `shell.css`; SF Pro and SF Mono through `Theme.Fonts` (I8).
- Delete `Design/Tokens.swift`, the `design_swift` example and the smoke
  `platform_design_tokens_for_ios` in the same change.
- Tests: the bar's routing; the group pills' state (`UserDefaults`, per device like the web's per
  browser).

### 3. Timeline home

- Rebuild `TimelineScreen` from the mock-up's Home: dotted ground and mark; the two hero tiles
  (from `pinned`: cards by state, live runs with their cost); Needs you (a card row per pending
  card or approval, Approve on `ready` cards opens phase 4's sheet; the live rows); the pills
  with counts from the summary and the incomplete state; the spine by day with its day summary.
- A thread opens in place: facts, its children on a time chart for landings (start and end of
  each CI job, retries marked), the row's actions (`run-stop`, `land-cancel`, `land-approve`,
  `site-rollback`).
- Reads unchanged (`timeline_list`, `timeline_summary`); `TimelineTests` keep decoding the
  fixtures.

### 4. Cards in the app

- `Platform/Cards.swift`: `CardView` decoded from `cards::View` (state, kind, who, may_approve,
  writes, inputs, checks, steps, waits, outcome); `TimelineRow.card` for pinned rows. Tests from
  `fixtures/app_cards.json` (every state there: failed, draft, ready, waiting, done).
- `CardScreen` (I4): inputs by kind (secret as a secure field, toggle, text, number), Check
  (`/console/card/check` with `values`), Discard, Approve.
- `ApproveSheet` (I5): `card-approve` begin with the card id and `{values}`, the passkey over
  the challenge (`PasskeyPrompt`), finish; a `reveal` turns it into the show-once sheet. A
  secret's value lives only in the sheet's state and is dropped when it closes.
- `card_propose` cards from agents appear like any other (they are pinned rows).

### 5. Activity

- `ActivityScreen` from the mock-up (first screen and full length): range (1, 7, 31 days, All;
  remembered), the pending approvals at the top, cost (total, by group, stacked by day, the
  model-cost note), what happened (a lane per group from `spans` and `events`, marks open their
  thread), approvals by outcome with the failure reasons, by tool and by space, landings by
  outcome with the latest failure, and a card listing the sources that did not answer with Try
  again.
- Reads: `timeline_summary` with phase 1's `incomplete` and `breakdown`.

### 6. Spaces and settings

- One sheet from the bar's Settings or the space chip: every space with its waiting count and a
  line from its record, All spaces first; then the selected space's settings: the Cloudflare
  account (Relink… proposes a `linked-relink` card; Continue at Cloudflare opens
  `/linked/begin` with the card id in `ASWebAuthenticationSession`), Access, and the areas from
  `console_manifest`'s `capability_areas` with their parts.
- Settings only read (A8): each changeable value has Change…, which proposes a card (or opens the
  one already open) and pushes `CardScreen`. `Screens/Options/*` lose their own saves
  (`OptionsSaves`, the record diff bar) and propose cards instead.
- The area screens kept (Site, Storage, Source, Metrics, Sessions › Compare, Platform) are pushed
  from the sheet; `AreaRegistry` stays as the one switch.

### 7. Notifications and Live Activities

- APNs payloads for a card that becomes `ready` or `failed` and for a landing that needs the
  person; categories with one action, Review, which opens the card (I10). Server: the
  notification sends in `apns` from the card's state change and the Lander.
- A widget extension target (`project.yml`) with a Live Activity for a landing: its steps
  (rebase, test, deploy per Worker, landed) and elapsed time, updated by APNs `liveactivity`
  pushes from the Lander. If the target changes what `ios/ci/check.sh` runs, the change waits
  for the person's delegate.
- Needs APNs turned on (ios.md phase 6, prepared and off): the person's step.

### 8. Release and retire

- `ios-check`, then `ios-release` at main's head; TestFlight.
- Delete the tab shell: `ShellBar`, `EditTabsView`, `TabLayout` and `TabLayoutStore` (and their
  tests), `MoreScreen`, and `ConsoleAPI.write`'s use for card actions.
- Server (deferred): once testers have the new build, make card actions answer 410 to the
  bearer too. Until then, keep the aliases for installed clients that need them.
- Docs: this plan's status and log; ios-app-redesign.md and console-approvals-home.md point
  here; the README row.

## Open questions

1. Accent: the app follows pigeon.dev and the console (pink, #B03A6A). incumbent-a.example.test uses
   purple (#6A4C9C). Assumed pink.
2. Fonts: SF on iOS (assumed), or Inter and JetBrains Mono bundled to match the web exactly.
3. Areas: kept, reached from Settings (assumed), or dropped where the timeline covers them.
4. Live Activities need APNs on; until then phase 7 ships the categories only.

## Log

- 2026-12-02: planned from the mock-up with the person: the Needs you headline removed for two
  hero tiles; "spine" renamed Timeline in the app; Activity shown full length.
- 2026-12-02: phase 1 landed. `733aa150` folds the visible `next` chain but leaves a waiting
  successor pinned. `b1c01801` accepts bearer `card-approve` with the same person- and
  card-bound passkey assertion as the web. `app_cards` already accepted the bearer.
- `ce5bf9fb` keeps the decision in `state` and uses the execution outcome for the tone. A
  provider failure shows the HTTP status and recognized codes, not the path or message. Other
  unrecognized execution errors point to the approval rather than repeating unchecked text.
  Landing detail is shortened before it leaves `land_list`, at a word boundary.
- For Activity, read `incomplete` alongside `unavailable`. Each `groups.<group>.breakdown` has
  `by_outcome`, `by_space`, `by_tool` (tool, else row kind), and `failure_reasons`. Each is a
  list of `{key, count}`, most frequent first, at most eight. These count individual records,
  including folded children; the existing `count`, `events`, and `spans` still describe threads.
  The [summary fixture](../../src/capabilities/src/console/web/fixtures/timeline_summary.json)
  shows the wire format. Server CI passed all 665 smoke tests.
- 2026-12-02: phases 2–6 landed. Timeline and Activity replace the old area tabs. Settings opens
  a space’s areas and proposes changes as cards. For Cloudflare relink the app opens the web
  card in a system authentication sheet: the console posts the card id to `/linked/begin` using
  its own session cookie. Closing the sheet does not mark the grant ready; Check reads it again.
- 2026-12-02: [ios-check](https://buildkite.com/pigeon-security/pigeon/builds/122) passed all 41
  simulator tests at main’s `02ce9610db00`. [ios-release](https://buildkite.com/pigeon-security/pigeon/builds/123)
  uploaded **0.2.0 (54)** from that commit. Apple reports `VALID`. The server aliases were not
  retired. Confirm testers have updated before changing those routes. Notifications and Live
  Activities (phase 7) were not part of this release.
