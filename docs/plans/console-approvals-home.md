# Every console change is an approval card on Home

Status: **built** (2026-12-01), phases 0 to 5 on `claude/approvals-home`, landed as one unit.
The app now supports cards. The [iOS timeline plan](ios-timeline-app.md) tracks the remaining
phase 6 step: retire the old bearer write routes after testers have updated.

Design: the mock-ups made in a session, "Approvals on Home"
(https://claude.ai/artifact/1ERE78D5zdbB1rRAtp9S9u, spec and states) and "Approvals in the
console" (https://claude.ai/artifact/Pd8DzdT3DYF5L5rgTCy8Ju, the cards inside the real shell),
and the implementation plan doc (https://claude.ai/artifact/5kLCTXhg1NAtHfEgEfEuL1). Once this
plan exists it wins where they differ ([README](README.md)).

## Why

In one week: a Set button for the DigitalOcean compute key did nothing (its write was not
declared); the B2 read key's Set failed with "The provider did not allow a read of the approved
bucket prefix" and no provider code, and "Use owning account" was a separate approval elsewhere;
the Cloudflare link panel vanished from the settings sheet, so relinking needed
`/app/<instance>/overview`; the federation dialog failed with "missing field tools" when nothing
was ticked; approvals were spread over the approvals list, Settings and capability pages.

## Decisions

| Id | Decision |
| --- | --- |
| A1 | Every console write that changes configuration goes through a card. Only the one-click actions of A7 keep their own begin and finish. |
| A2 | A card is an approval record of kind `card` (`cards::KIND`), pending from the moment it is proposed. Its payload ([`cards::Payload`]) holds its writes, checks and steps; its state ([`cards::State`]) is computed, not stored. |
| A3 | Checks run on the server (`Capability::write_probe`, defaulting to `write_check`). A provider's refusal is kept verbatim in a check's `code`, beside a plain sentence. |
| A4 | The passkey signs the approval's digest, which covers the writes (a secret by its SHA-256) and the check results. Changing a write moves the card back to Draft. |
| A5 | Parts of one intent are one card with several writes, made in order under one passkey: a B2 key and "use owning account" (`instance-put`, then `data-ingest-connection-key-set`). |
| A6 | A card can wait for other cards (`waits`); it cannot be approved until they are done. |
| A7 | One-click, as today: `run-stop`, `run-note`, `run-extend`, `land-cancel`, `site-rollback`, `site-deploy`, `digitalocean-droplet-start`, `digitalocean-droplet-cancel`, and the approval decisions themselves (`approval-approve`, `approval-deny`, `land-approve`). |
| A8 | Settings and Capabilities only read. Each changeable value has Change…, which proposes a card (or opens the one already open for it). The Cloudflare account has a fixed panel on Overview with Relink…. |
| A9 | **Secrets are never at rest before approval.** A secret's value is sent to `check` (to probe the provider) and again with the passkey at approve, where its SHA-256 must equal the one checked; the card stores only the digest. This answers the plan's open question 1 with its rollback option (no sealed hold); a sealed hold can come later. |
| A10 | Who approves, by default: an owner of the card's space; an operator too for `ingest` and `plan` cards. Enforced on the server at approve. |
| A11 | A card's writes are made in the approve request itself (as the console's own writes are today), not by the Approver: so a secret is never queued, and a token or invite is shown once in the answer, never stored in the outcome. |

## The contract

Code: `src/capabilities/src/cards.rs` (types), the fixture
`src/capabilities/src/console/web/fixtures/app_cards.json` (a recorded `app_cards` answer), and
`tests/smoke/cards.rs`, which keeps the two in agreement.

### Stored

An approval record: `kind: "card"`, `subject` the space, `payload` a `cards::Payload`
(`space, kind, title, why, asked, writes, checks, checked, steps, waits, who`), `digest` =
SHA-256 of the canonical `{writes, checks}`. `caller_id` is who proposed it. Lifetime 7 days
(`INSTANCE_DRAFT_TTL_MS`).

### State (computed)

| State | When |
| --- | --- |
| `draft` | a write's `change` is null, or `checks` is null, or `checked` ≠ the digest of `writes` |
| `failed` | a check is `fail` |
| `waiting` | checked, nothing failed, and a card in `waits` is not `done` |
| `ready` | checked, nothing failed, nothing to wait for |
| `applying` | approved, writes being made |
| `done` / `broken` | `outcome.status` done / failed |
| `denied` / `expired` | the record's state |

### Routes and ops

All JSON POSTs, by session cookie or by the app's bearer, like `/app/op`.

| Route | Body | Does | Answers |
| --- | --- | --- | --- |
| `/console/card/propose` | `{space, kind?, title?, why?, writes: [{action, target, change?}], waits?, from?}` | Checks each action is a card action (not A7) and its target parses; membership operator or above on `space`. Creates the record; `kind`, `title`, `steps` and `who` default from the actions. A card for the same `{space, writes' actions and targets}` already open is answered instead (Change… twice opens one card). | `{card: View}` |
| `/console/card/update` | `{id, writes}` | The proposer or an owner replaces the writes; checks are cleared. | `{card: View}` |
| `/console/card/check` | `{id, values?: {"<write index>": {value}}}` | For each write: bind its change (with the secret's value from `values`), membership, then `write_probe`. Stores the checks and `checked`; a secret's value is used and dropped. | `{card: View}` |
| `/console/card/discard` | `{id}` | The proposer or an owner ends a card that is not approved, no passkey. | `{ok: true}` |
| `/console/write/card-approve/{begin,finish}` | target: the card id; change: `{values?: {"<write index>": {value}}}` | `Policy::Approval`: the passkey is bound to the card's digest. At finish: the card is `ready`, the person may approve it (A10), each secret's SHA-256 equals its bound digest; then `approval.decide` and each write's `write_make` in order, as the approving person. The outcome is recorded (`approval.outcome`), never a revealed value. | `{message, card: View, reveal?}` |
| op `app_cards` `{space?}` | | The open cards (and those ended in the last day) the person may see. On the `/app/op` allowlist. | `[View]` |
| `timeline_list` | | Pending cards are `pinned`, with `card: View` on the row. | |
| MCP `card_propose` | `{instance, action, target, change?, title?, why?}` | An agent asks the person for a change; the card waits on Home. Answers the card id; `approvals_status {id}` answers its state. | |

### Relink through a card

- The console proposes `{space, writes: [{action: "linked-relink", target: "<instance>", change: null}]}` (kind `link`).
- **Continue at Cloudflare** posts `/linked/begin {instance, card: "<card id>"}` and opens the URL it answers.
- The callback, when the state names a card, does **not** save the link: it seals the new tokens as the instance's pending link (`linked:pending:<instance>`, 30 minutes), and its page links back to `/app/<instance>#card-<card id>`.
- `write_probe` for `linked-relink` reads that pending link: is it there, is it for the record's account, does it have every scope the instance's capabilities need, and when does it expire. Each failure is a readable check with a code (`account_mismatch · got <account>`). With nothing pending, one `pending` check says "Waiting for Cloudflare".
- `write_make` swaps the pending link in (`linked.save` with the previous link's digest, as the callback does today), then revokes the old token.
- Without `card`, `/linked/begin` and the callback keep today's behaviour, for the app.
- `linked-relink` is a `write::ACTIONS` row (core), handled by `Cap("linked")` (probes), with `Target::Instance` and `Change::Nothing`.

The old `/console/write/<action>/{begin,finish}` of a card action answers 410 to the web ("made
through a card on Home") and stays only for the app's bearer (`write::app`) until phase 6.

## Work packages (built in parallel, landed as one unit)

Each package owns its files; no two edit the same file. The base commit (phase 0) holds the
contract above.

| Package | Phases | Owns |
| --- | --- | --- |
| **core** | 1, 4 (server), 5 (routes) | `src/core/src/approval.rs` (if needed), `approvals.rs`, `users.rs` (Directory approval ops), `console.rs`, `console/write.rs`, `console/web/ops.rs`, `cards.rs` (beyond the types), `timeline.rs`, `approver.rs`, the `card_propose` tool, `tests/smoke/cards.rs` |
| **probes** | 2, 3 (server) | `write_probe` for credentials and links: `ingest.rs`, `ingest/*`, `digitalocean.rs`, `digitalocean/*`, `secrets.rs`, `linked.rs` (relink through a card: the new `linked-relink` action's target and change are defined there and registered by core), `federation.rs` and its options (no tools is a field problem, never a parse error); their scenarios in their area files under `tests/smoke/` (not `cards.rs`, not `console.rs`) |
| **console** | 2, 3, 4, 5 (web) | `console/web/**` (`shell.js`, `shell.css`, `views/*.js`, `fixtures/*` other than `app_cards.json`), `tests/smoke/console.rs` |

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | This plan, the contract types, the fixture, the probe default | done |
| 1 | Cards stored, proposed, checked, approved and made; `app_cards`; pinned in the timeline; `card_propose` | built |
| 2 | Needs you draws cards; every credential is a card, with provider codes | built |
| 3 | Relink, record changes (federation, area Enable/Disable, email forwarding) and ingest plans as cards | built |
| 4 | Access and platform settings as cards; who approves per kind | built |
| 5 | Settings and Capabilities read-only; web begin/finish of card actions refused | built |
| 6 | iOS: cards in the app; the bearer aliases removed | cards in TestFlight build 54; bearer aliases retained until testers update |

## As built

Where the building departed from the contract above, or left something open:

- A card is kept 7 days; cards do not count toward the 5 pending approvals a caller may hold,
  but at most 50 open cards each. A card already open for the same space and writes is answered
  to whoever proposes it again. The request key is stored as `summary.request`: a summary field
  named `key` is redacted by `approval::new`.
- `approval-approve` refuses a card (only `card-approve` approves one); `approval-deny` denies it.
- A proposer-chosen `kind` never lowers who approves: the strictest of the writes' kinds holds.
- The silent Set: every declared credential's `set` already named an action; the hole left was
  that DigitalOcean's and Data Ingest's `write_check`/`write_make` sent an unknown action to the
  API-token save. Each capability now refuses writes it does not list (`WRITES`), and
  `options::every_credential_set_has_a_write_that_handles_it` checks both directions.
- A relink's pending link is kept per instance, not per card: two relink cards open for one
  instance see the same pending link. `/linked/begin` checks a card id's shape, not that the card
  is open.
- The async route code in `cards/steps.rs` has no Workers or Durable Object harness in the smoke
  suite; the scenarios cover the pure rules, `pigeon_core::approval`'s steps and the Directory's
  SQL. A live check on `dawnajones` is the first thing to do after deploy: the B2 key card, the
  relink card, the plan and the dry-run ingest card, in that order.
- Main's `connections::provider_refusal` (landed alongside) set the rule that a refused S3
  listing names the HTTP status and the provider's `Code`, never its `Message`, which can echo
  the key ID. The `read-prefix` check follows it: its code is the status, the S3 code, the bucket,
  the prefix and the key's bucket.
- Fixture mode shows the sample cards under All spaces: their spaces are not in
  `instances_list.json`.

## Not changed

- `.pigeon/policy.toml`: card applies are console writes under the same membership checks and,
  for tool handlers, the same `call_tool` gate. No new action kind.
- `.claude/settings.json`, `ci/`.
