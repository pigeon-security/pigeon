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
  - Phase 3: federation's read tools were a `list` with a pattern (a choice holds one value);
    the follow-up makes them a `multi` of `Source::FederationTools`.
  - Phase 3: a drawer whose capability is off writes the answer's `enable` at its field with the
    settings it sets, so setting publishing's site and approving turns publishing on.
  - `Check` (both kinds) has `shown_if`, as a setting does: the resolver leaves a check whose
    setting is unset out of the drawer (DigitalOcean's runner check, with runner checks off).
- Follow-up (landing 4), all additive; a client that does not know a kind draws nothing for
  it:
  - `Kind::Modes { modes }` (`"kind": "modes"`): ONE choice whose options each write several
    record fields. The setting's `path` names the choice, not a field. Each `Mode {value, label,
    hint, writes, credentials}`; each write `{path, put}` with `put` one of `absent`, `true`,
    `text` (`{"put": "text", "text": "…"}`) or `answer` (`{"put": "answer", "tool", "at"}`: the
    value at `at` in read `tool`'s answer, else the record's own value there). The record matches
    the first mode whose every write it holds (`options::mode_matches`; `answer` matches any set
    value); one matching none shows `value: null` and the declaration's rules say why. A mode's
    `credentials` are shown while it is chosen and hidden while another is.
    Answer: the `SettingAnswer` has `kind: "modes"`, `value` the matching mode's `value` (or
    null), `fields` every path the modes write (a problem on any of them is this setting's), and
    one `ChoiceAnswer` per mode with `json: null` and, new and omitted when empty, `hint`,
    `writes: [{path, record_path, json}]` (`json` null: write it absent), `credentials` (ids) and
    `why` (it cannot be chosen yet: "Save the large-file key first."). Clients write every
    `writes` entry of the chosen mode.
    `data`'s large-file uploads are one: Off / Pigeon mints the key / I provide a key. "I provide
    a key" writes `multipart_mint` absent and `multipart_publisher` from
    `data_ingest_multipart_check`'s `saved_fingerprint`: `data-multipart-key-set` keeps the
    fingerprint of the key it saved (Directory, 30 days), the check answers it with `state`
    `saved` until the record binds it, and the drawer keeps "I provide a key" chosen through the
    reload after the key is saved, so the next record change binds it. No mode writes both, and
    `data`'s rule still refuses a record that holds both (`catalogue::problems` keeps refusing
    the fields on any other capability). The large-file key's probe reads `state`
    (`verified`, `saved`, `failed`).
  - `Kind::Multi { choices }` (`"kind": "multi"`): several of a set of choices, an array in the
    record (none: absent). Its `value` is the array of choice values, its `choices` as a
    choice's. Federation's grant `tools` are one, from `Source::FederationTools`.
  - `Check::Each { id, label, shown_if, list, items, tool, keys }`: one read check per item at
    `items` in `list {instance}`'s answer, `tool` called with `instance` and each of `keys` from
    the item, `label` with `{key}` replaced. It answers ordinary read checks (`id`
    `<id>:<key values>`), each with `auto: true` (new, omitted when false): run as the drawer
    opens. `site_passkeys` declares Visitors, one per gated site's hostname (`app_site_hosts`
    → `app_site_visitors {instance, site, host}`).
  - `Options::attention` (server-only): an `Attention` a capability says needs doing when no
    problem does, so a record it speaks of stays valid. Jobs on a linked instance with no audit
    bucket: "Audit setup required", on the row and the drawer.
  - `SettingAnswer.unavailable` (new, omitted when null): why a choice from a source has nothing
    to choose (only an operator may choose; the Jobs audit plan's refusal). Clients show it in
    place of the control, with no "Not set" option. A source that does not apply to the
    instance (the Jobs audit bucket on home) also answers `shown: false`. A value the record
    holds that the source does not answer is kept as a choice.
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
| 4 | follow-up | `modes`, `multi`, each-checks, attention; data's large-file choice; Jobs audit on home |
| 5 | 7, phase-5 gaps | platform settings in drawers (server + web), iOS; phase-5 gaps |

## Phase 7 and phase-5 gaps

Phase 7: settings whose value is not in any record and whose save is an existing write. All
additive; a client that does not know `saves` draws nothing for them.

- Declaration: `Connection::Saved(Saved)` (`"kind": "saved"` in `connections`), not a field on
  `Setting` or `Options` (either would change every declaration's struct literal). `Saved {id,
  label, hint, action, read, from, into, home, settings}`: `action` the `write::ACTIONS` id that
  saves the group, `read` a console read (`ops.rs` READS) taking no arguments whose answer holds
  the current values, `from` `[setting path, dotted path in read's answer]` pairs (a setting not
  listed is at its own path), `home` (offered on home only), `settings` ordinary `Setting`s whose
  `path` is where the value goes in the write's change. `into` says how:
  - `change`: each changed value, as text, at its dotted path (`set.planner` → `{"set":
    {"planner": "…"}}`, `Change::Models`);
  - `numbers`: each changed value as a whole number at its path (`Change::Caps`);
  - `target`: the one toggle as the write's target, `on`/`off`, change null (`Target::Switch`).
  The smoke walker builds that change from sample values and runs the action's own `target` and
  `change` checks, so `begin` takes what the drawer sends unchanged.
- `Source::Models` (`"models"`): the model catalog from `ai_agents_models`' `tiers`, each
  provider (`"anthropic"`, "its model for the slot's tier") then each `provider/model`.
- Answer: `Drawer.saves` (omitted when empty), one `SaveAnswer {id, label, hint, into, settings,
  save, unavailable}` per group. `settings` are `SettingAnswer`s with `record_path: ""` and
  `value` from the read (a number as text for `numbers`). `save` is the write `{action, title,
  destructive, target, change: null}` (for `target`, the current `on`/`off`, which the client
  replaces with the chosen one); null with `unavailable` ("Concurrency caps could not be read.")
  when the read failed. The client sends only the settings it changed, with the ConfirmDialog
  and passkey, never through the record diff bar; it cannot write a slot absent (the write has
  no unset), so an optional slot left unset is not sent. `reads` names `read`, `writes`
  `action`, for shown groups only. `problems` never sees them (nothing is in a record).
- Declared on `models` (`defaults`: eight slots, `model-defaults`), `ai-agents` (`limits`: the
  three caps, text with a pattern and check, `agents-config`) and `land` (`approval`: one toggle,
  `land-approval`), all home-only, in `console/platform_settings.rs`.
- New read `app_land_approval` (no arguments; viewer on home): `{on, by, at}` from the Lander's
  `approval_get`. There was no read of it before.
- Recorded answers: `capability_options.{models,ai-agents,land}.json`, from a home record.
- Web: `views/options.js` draws each group (`savedGroup`) in the Settings section, with its own
  Discard and "Save with passkey"; a drawer whose record is read-only says its settings save
  with their own write, and shows no record-version warning. Platform › Models keeps the
  defaults, caps and providers' catalog tiers and key status as read-only tables; its per-row
  Edit dialogs are gone, and "Edit model defaults" / "Edit caps" open the `models` and
  `ai-agents` drawers. Capabilities on home gives a built-in capability that is declared
  (models, ai-agents, land) a Manage button, so landing approval is set in `land`'s drawer
  (there was no toggle for it in the console before).

Phase-5 gaps (branch `claude/capability-options-p5-gaps`), all additive; a client that does not
know a field draws nothing for it:

- A credential may say where it is kept outside pigeon, and offer record changes beside Set.
  Declaration (`Credential`, server-side and in a remote Worker's `options`): `held:
  {at, text}` and `offers: [{id, label, hint, when, writes}]`, each write a mode's `Put`
  (`{path, put, ...}`) whose `path` may name the item as `{key}` and whose `answer` `at` is read
  in the credential's entry in `tool`'s answer (the item's entry, for a collection's credential).
- Answer (`CredentialAnswer`), both omitted when empty:
  - `held`: a sentence, the declaration's `text` with `{value}` replaced by the text at `at` in
    the credential's entry ("Kept in the owning account's Secrets Store as INGEST_SRC_…: create
    that secret there …"). While it is present `set` is null and `why` null: pigeon cannot write
    the credential. The clients show the sentence in place of Set; Verify stays.
  - `offers: [{id, label, hint, writes: [{path, record_path, json}]}]`: offered only while the
    credential's entry has a value at the offer's `when`. A client draws each as a button on the
    credential's row; choosing it stages every `writes` entry into the drawer's record diff
    exactly as a chosen mode's (`json` null: write it absent), and the drawer's `save`
    (`instance-put`) sends it. No new write action: the offer is a record change.
- Data Ingest's read key uses both. `data_ingest_connections` answers, per connection, the new
  `owning_account_generation` (43 URL-safe characters, 32 random bytes, as the old console
  minted client-side) while the instance has an owning account (linked, with a standalone Data
  Worker) and the connection is not staged there (`ingest::connections::may_use_owning_account`).
  "Use owning account" writes it at `data.ingest.source_generations.<name>`; after the save the
  listing answers `state: owning_account` with `slot`, and the row shows `held` with the slot to
  create (state `saved`). Nothing is kept until the record is saved.
- Field placement is the declarations' (`options::misplaced`, run by `options::problems` for
  every capability the record lists, on or not): a `CapabilitySettings` field set on a
  capability whose declaration does not name it is refused at that field's path, "The capability
  "x" does not accept …" (the catalogue's old words per field). A declaration names a field by a
  setting's first path part (a modes setting by its modes' writes), a collection's path, or a
  credential offer's writes; `options::KEPT` adds the fields a capability keeps with no setting
  drawing them (Data Ingest's `source_generations`, `backblaze`, `scaleway`; data's `tier`,
  `backup`, `read`). A capability with no declaration may hold only `placement`. Unknown and
  always-on names stay the catalogue's to refuse. `catalogue::problems` keeps only the non-field
  rules (unknown, always-on, home-only, linked, placement, requires); data's own tier and backup
  checks moved into its `Options::rules`; the Jobs audit bucket elsewhere is refused by the
  same check ("does not accept an audit bucket"), so `record::validate` no longer has its own
  loop. Checked against the 4 stored records: no new problems.

## Gather deadline (fix after landing 7)

- Both reads run every live lookup at once (probes, saved reads, `credentials_expiry`,
  `instances_list`, members, the link), each boxed at `options_read::LOOKUP_MS` (3 s), well
  under the console's 10 s `READ_MS`. A lookup that runs out of time is recorded in
  `Facts.late`; a capability whose probes (or, for slots, `secrets_list`) are late answers the
  warn pill `options_read::LATE` instead of a state guessed from the gap, after any record
  problem or missing link scope. A late choice source answers `unavailable` with the same text.
- Web Capabilities: if `capabilities_options` fails anyway, every capability still gets Manage
  (its drawer reads its own options) and the page says so with Retry, instead of silently
  falling back to the old buttons. iOS already shows the error with Retry.

