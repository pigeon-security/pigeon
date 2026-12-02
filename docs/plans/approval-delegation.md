# Time-bound approval delegation

Status: **building** (2 December). Branches `claude/delegation-a` (model, storage, tools),
`claude/delegation-b` (the ingest plan's facts) and `claude/delegation-c` (console and this
document).

The person asked: tonight's ingest runs each wait for their passkey, and they will be asleep. They
want to let one agent approve the next few runs for them, **only** runs that match exactly what
they looked at, **only** until a time they choose, and to take that back at any moment. Nothing
else the agent asks for may get past them.

A delegation is a grant: the person, with their passkey, lets one agent approve, without them, at
most a few requests that match the grant exactly, until it expires. Anything that does not match
still waits for the person, as today.

## Threat model

The agent is the party the grant is about, so it is the one the design does not trust:

- **An agent that writes its own grant.** It may propose a grant; only the person's passkey turns
  a proposal into a grant. The proposal is an ordinary approval (`approval_grant`), decided on the
  console like any other.
- **An agent that widens a grant once given.** A grant is stored as the person approved it. No
  tool extends its time, adds uses, adds objects or changes its constraints. A wider grant is a new
  proposal and a new passkey.
- **An agent that dresses a different request as a matching one.** The matcher is closed-world
  (below): it compares every fact of the plan to the grant, and refuses a plan that carries a fact
  it does not know.
- **An agent that uses a grant for another tool.** The allowlist names one tool; every other is
  refused, and a never-list refuses the dangerous ones by name even if the allowlist were ever
  wrong.
- **Another agent, or another person's request.** A grant is for one grantee (a service user
  acting for the person) and one person's approvals on one instance.
- **A grant the person forgot.** Each expires in at most 24 hours and holds at most 3 uses; the
  console shows the ones in force on Needs you, each with Revoke.

What it does not defend against: the person approving a grant they did not read. The passkey
screen shows exactly what is granted, line by line, so that reading it is enough.

## Invariants

1. **Only the person's passkey makes a grant.** A grant exists only once the person approves an
   `approval_grant` approval on the console with their passkey. The agent may propose; it can
   never approve, extend or widen one.
2. **A grant is narrow.** One tool, `data_ingest_plan` (approval kind `ingest_run`, adapter
   `digitalocean`); one instance; closed-world constraints; it expires at most 24 hours after it
   is made; 1 to 3 uses, 1 when not given.
3. **Using a grant is one checked step.** `approvals_approve_delegated {id, grant}` checks the
   request against the grant, takes one use atomically, and approves it with `decided_by` the
   agent and `delegated_by_grant` the grant's id; it writes an audit line. The person can revoke
   the grant at any time.
4. **The person sees exactly what they grant.** The passkey screen shows the grant's lines, its
   limits and its expiry, and what approving it lets the agent do.
5. **No change to the policy or the gate.** `.pigeon/policy.toml`, `.claude/settings.json` and
   `ci/` are unchanged (below).

### Never

These are refused by name, whatever a grant says: `data_archive_delete_*`, `instance_retire_*`,
`deploy_token`, `source_token`, `passkeys_*`, `users_*`, `policy*`, `approvals_grant*`,
`approvals_approve_delegated`, `card*`. The allowlist is the real guard; the never-list is there so
that a mistake in the allowlist cannot reach these.

## The matcher

`pigeon_core::approval_grant::matches` is pure and closed-world. A grant's constraints for
`data_ingest_plan`:

| Constraint | Matches when |
| --- | --- |
| `instance` | the plan's instance is the grant's |
| `connection` | the plan's connection is the grant's |
| `keys` | the plan's objects are **exactly** the grant's set: none more, none fewer (stored sorted and distinct; the console shows their count and SHA-256) |
| `dry_run`, `keep_archives` | equal |
| `reopen_kept_archives` | equal, when the plan sets it |
| `max_live_bytes` | the plan's live cap is set and at most the grant's |
| `max_usd` | the plan's cost bound (the hourly price over its time limit, and its volume) is at most the grant's |
| `max_minutes` | the plan's time limit is set and at most the grant's, when the grant names one |
| `allow_continuation` | a plan that continues an earlier run matches only when this is true (false by default) |

The plan's facts come from its approval's payload (`ingest::delegation_facts`), read with unknown
fields refused. A plan that sets anything the matcher does not compare (`only`, `over`, a shard, a
revalidation, a prefix) does not match. The first difference is the answer: it is the reason the
agent gets back, and the request waits for the person.

## Lifecycle

1. **Propose.** The agent calls `approvals_grant_propose` with the tool, instance, constraints,
   `expires_in_minutes` (at most 1440) and `uses`. The caller must be a service user acting for a
   person. The spec is checked (`validate_spec`), and an `approval_grant` approval is made for that
   person, with the grant's lines, its objects and their SHA-256 as its summary. The person is
   notified as for any approval.
2. **Passkey.** On the console's Needs you it shows as "Let *agent* approve `data_ingest_plan` on
   *instance*": the grant's lines, the objects folded under their count and SHA-256, the expiry as
   a clock time and how far off, and "Approving lets *agent* approve, without you, at most N
   requests that match exactly, until T. Anything else still waits for you. Revoke any time."
   Approving needs the person to own the instance. The passkey is bound to the approval's digest,
   which covers the spec. On approval the Directory checks the spec again and stores the grant
   (`approval_grants`, id = the approval's id).
3. **Use.** For a waiting `ingest_run` approval of the same person on the same instance, the agent
   calls `approvals_approve_delegated {id, grant}`. In one Directory step: the grant is usable
   (this grantee, not revoked, not expired, uses left), the plan matches, one use is taken
   (`UPDATE … SET uses_left = uses_left - 1 WHERE … AND uses_left > 0 AND revoked_ms IS NULL AND
   expires_ms > now`, which must change exactly one row), and the approval is approved by the agent
   under the grant. Then it runs on approval as any approved plan does (`approvals-auto-run.md`).
4. **Expire or revoke.** A grant ends at its expiry or when its last use is taken. The person ends
   it sooner with **Revoke…** under Active delegations on Needs you: the console's `grant-revoke`
   write, with their own passkey bound to the grant's id. It is console only: never by an app's
   bearer, never by the agent. A use already taken stays taken; nothing new matches.

## Audit

- Every use writes a policy audit line (by `delegation`): the grant, the approval, the agent.
- The approval keeps `decided_by` (the agent) and `delegated_by_grant` (the grant). The timeline
  shows it as "approved by *agent* under grant *id*, not by you"; `approvals_status` answers
  `decided_by_person: false` for it.
- The grant keeps who made it, who it is for, its spec, the approvals it was used for, and when and
  by whom it was revoked.

## Why the policy does not change

The policy decides **which calls need the person's passkey**; delegation does not change that. An
`ingest_run` plan still makes an approval that waits for the person. A grant only lets one more
party decide that one approval, under limits the person set with their passkey, so the passkey is
still the source of every decision: once on the grant, instead of once per run. Nothing in
`.pigeon/policy.toml` is needed for it, and nothing there is weakened.

`.pigeon/policy.toml` already has an `approval = "delegate"`: the `gate-changes` rule, where a
change to what the gate runs (`ci/`, `.pigeon/ci.toml`, the toolchain) waits for the person's
delegate. That is a different mechanism: it is about landing commits, decided by a person the owner
named, and it is untouched here. This document's grants are about approvals of tool calls, decided
by an agent within a grant.

## Console

- **Needs you**: a grant to approve shows as above, with Deny and Approve with passkey
  (`approval-approve`, bound to the approval's digest). The delegations in force are listed under
  "Active delegations": the agent, the instance, the uses left, the expiry, and Revoke…
  (`grant-revoke`, a danger button).
- **The timeline**: an approval made under a grant says so, and by whom.
- `app_inbox` passes `grants` (waiting for the passkey) and `delegations` (in force) through,
  filtered by instance like the rest.
- iOS: nothing yet. The app does not draw grants or delegations; a grant is approved and revoked on
  the console.
