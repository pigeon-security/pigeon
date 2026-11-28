# Capability options

The plan is the Claude Doc "Capability options: drawn from declarations"
(https://claude.ai/artifact/U3BdN39G7RFCRHUhH7MUFy). This file records the contract fixed before the
build began, and how the build is split.

## Contract (wave 0)

- Types: `src/capabilities/src/console/options.rs`. The declaration (`Options`, `Setting`, `Kind`,
  `Connection`, `Credential`, `Probe`, `State`, `Check`, `On`, `Summary`, `Pattern`, `Rule`,
  `Problem`) and the two answers (`Drawer` for `capability_options {instance, capability}`, `List`
  for `capabilities_options {instance}`). Their `Serialize` derives are the JSON.
- Deviations from the doc's sketch, each to make the JSON or the check work:
  - `Kind::Choice { choices }` (a struct variant, so the kind serializes flat as `"kind": "choice"`).
  - `Text` and `List` carry `max`; a `pattern` is a `Pattern { regex, check }`: `regex` (JavaScript
    syntax) for the clients' hint, `check` (Rust) for the platform, which is the one that counts.
    There is no regex crate in the Worker.
  - `Connection::Collection` has an `id`; `Input::Pair` names its two parts.
  - `Options` gains `on: On`, `effect` (Disable's sentence) and `rules: &[Rule]` (not serialized).
  - Phase 3: `Kind::Choice` gains `default` (the choice an absent value means: a redirect's
    `301`). The resolver shows it for an absent field, and that choice's `json` is null, so
    choosing it writes the setting absent. A placement's default is the catalogue's for the
    instance (`own_worker` for the data store on a linked instance, else `inline`; home's
    deployed one). Server-only: `SettingAnswer.value` keeps its meaning. A toggle has no default:
    the clients write its `false` as absent, so a setting whose absent value means yes (a
    redirect's `keep_path`) is a choice of Yes and No with default Yes.
  - Phase 3: a `rows` setting of a list may have an empty `key`: rows with no one distinct
    column (federation grants, kept distinct by `federation`'s rule).
  - Phase 3: a capability's secret slots (`Capability::secrets()`) are credentials in its drawer
    on home (whose Secrets Store `secret-set` writes), after its declared connections: state from
    `secrets_list`, expiry from `credentials_expiry`. A link that lacks the capability's scope
    (`relink_for`) adds a `needs_action` credential row, "Re-link to allow …", with no `set`.
  - Phase 3: `Source::Instances` answers federation's eligible peers (home with the linked
    instances, a linked one with home), `Source::Members` only to a person who may manage the
    instance, and `Source::JobsAuditBuckets` the one bucket `app_jobs_audit_plan` reviews (to an
    operator, in one drawer), whose choice carries `{"jobs_audit": "create"|"reuse"}`.
  - Phase 3: federation's read tools are a `list` with a pattern, not a choice of
    `Source::FederationTools`: a choice holds one value, and a grant's `tools` are several.
  - Phase 3: a drawer whose capability is off writes the answer's `enable` at its field with the
    settings it sets, so setting publishing's site and approving turns publishing on.
  - `Check` (both kinds) has `shown_if`, as a setting does: the resolver leaves a check whose
    setting is unset out of the drawer (DigitalOcean's runner check, with runner checks off).
- Recorded answers: `src/capabilities/src/console/web/fixtures/capability_options.<capability>.json`
  for `redirects`, `digitalocean`, `data-ingest` and `source` (nothing declared), and
  `capabilities_options.json` for the list. The fixture loader picks the file by the `capability`
  argument (there is no per-instance recording).
- Writes in an answer are `{action, title, destructive, target, change}`. A credential's `set` has
  `change: null`: the client fills `{digest}` / `{value}` exactly as `confirm({prepare})` does. A
  settings change is the drawer's `save` (`instance-put`, change `{record}` filled by the client
  from the record diff, plus any chosen `ChoiceAnswer.change`).
- A drawer lists every op and action it uses in `reads` and `writes`; the shell allows those beside
  its static `READS`/`WRITES`, and the platform still checks every call.
- Remote Workers send the serialized `Options` (without `rules`) as `CapabilityManifest.options`.

## Build

| Landing | Phases | Tracks |
| --- | --- | --- |
| 1 | 1, 2, Workers field | server (resolver, validation, ops, MCP tools, smoke test), web (`views/options.js`, drawer, shell), workers (`wire.rs`, `remote.rs`) |
| 2 | 3, 4, 5 | simple settings, digitalocean, data-ingest and data |
| 3 | iOS | SwiftUI primitives and screens |

Phase 7 (platform settings: models, ai-agents, land) is not in this build.
