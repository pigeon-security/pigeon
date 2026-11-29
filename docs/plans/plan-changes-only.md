# Plan approvals show what changes

Status: **built** (29 November), landing from branch `claude/plan-changes-only`. The iOS change is not compiled here (no Swift toolchain in the session); the smoke suite checks its wiring only.

The person asked: an instance plan's approval lists every step, most of them
`… : already there, unchanged`. A recent willowgraysen plan was about 20 lines, of which one or
two mattered. The approval should show **what changes**, plus what blocks or waits on the person.

## Decided (with Willow)

- **Each step has a kind**, read from its type (`plan::Step::kind`), never from its text:

  | Kind | Steps | Shown |
  | --- | --- | --- |
  | `stop` | `Conflict`, `Blocked` | first, as a warning |
  | `change` | every step `Step::changes()` names | as `+` lines |
  | `notice` | `Pending`, `Keep` (a capability waiting on a re-link, a record pigeon leaves alone) | after the changes |
  | `unchanged` | `Ok` | collapsed to one "N already in place, unchanged" line, which opens to list them |

  A new step type that is none of these is a `change` until said otherwise: shown, never hidden.
- **`instance_plan` answers `steps: [{kind, text}]` and `unchanged: N`** beside `plan`, and the
  `linked_plan` approval's summary keeps `steps` too. `plan`, the list of strings, stays as it
  was for agents and older code.
- **The digest does not change.** `plan::digest` hashes the typed steps, all of them, with the
  instance, version and account; the text was never in it. Hiding a line in the dialog changes
  nothing that is approved.
- **Approvals stored before this** have no `steps`: the console and the app show their `plan`
  in full, as before.
- **Apply results** (`done: [...]`) already list only what was done; they stay so.

## Where

- `src/capabilities/src/instances/plan.rs`: `Step::kind`, `plan::shown`.
- `src/capabilities/src/instances.rs`: `instance_plan`'s answer and the approval's summary.
- `src/capabilities/src/console/web/views.js`: the Inbox's linked plan (list and dialog).
- `ios/Pigeon/Screens/InboxScreen.swift`: the same, in the app.
- Tests: `tests/smoke/instances.rs` (each kind, and that `shown` keeps unchanged steps out of
  what is listed); `tests/smoke/console.rs` (the views read `summary.steps`).
- Fixture: `console/web/fixtures/app_inbox.json` carries a willowgraysen-shaped plan.
