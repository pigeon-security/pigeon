# Rewriting the source repository's history

Status: **built** on `claude/history-rewrite`. Never run by an agent: the owner plans, approves
with their passkey, and applies.

## Goal

Take private strings (instance names, people's names, account ids, bucket and connection names,
owner domains, personal addresses and object keys) out of the whole history of the source
repository, main on Artifacts and its GitHub mirror, once the current tree has been scrubbed. The
private replacement map (each real string with its placeholder) never appears in the repository,
in an approval, in an answer or in a log.

## Tools

| Tool | What |
| --- | --- |
| `source_history_rewrite_plan` | Rewrites a copy of main's whole history with the map, proves the result, keeps the new objects in a private bucket and asks the owner's passkey |
| `source_history_rewrite_apply {plan}` | Once approved: pauses landings, backs the old history up, moves main by compare-and-swap, force-pushes the mirror, deletes the agents' branches, resumes landings |

Both belong to the `mirror` capability (it already knows the Artifacts repository and the GitHub
copy and its token), offered when its `history` settings are set. Only the home instance's owner
(or a platform admin) may call them.

## Approval kind `history_rewrite`

- The plan creates an approval of kind `history_rewrite` whose approver is the owner who asked:
  only that person's passkey approves it (`approval::decide` refuses anyone else).
- The kind and both tools are on the delegation never-list (`approval_grant::NEVER`, and
  `NEVER_KINDS` checked on the target in `grants::delegation_refusal`): no grant can ever approve
  one, even a grant for an allowed tool. Apply also refuses a record decided under a grant.
- It does not run on approval (`approvals::follow_up` answers nothing for it): the owner first
  disables the GitHub rulesets, then calls apply within the approval's use window.
- Its payload, which the digest covers: repository, branch, old tip, new tip, the map's SHA-256
  (`Rules::digest`, over the sorted pairs), the plan pack's key and SHA-256, and counts. Never a
  string of the map. The summary the owner reads names commits and counts only.

## Where it runs: in core, pure Rust

No new machinery: the plan and apply run in `pigeon-platform` like the Lander and the mirror, over
the same git code (`pigeon_core::git` fetch and push, Artifacts tokens through
`land::merge::Session`, the mirror's `Copy`), R2 through the REST API (`pigeon_core::r2`).

A container job was considered and not needed. The whole history inflates to far more than a
Worker may hold (hundreds of MB for about 11 MB packed), so `pigeon_core::history::Store` keeps
the pack as it came, with an index of its objects, and inflates each object when read, keeping a
bounded cache (32 MiB) of recent ones, as git's delta base cache does. Measured natively on a
history of about 1,000 commits and 14,500 objects: indexing 0.4 s, rewriting 3 s, the new pack
17 MB. In the Worker it is a few times slower, within the request's CPU limit; a much larger
history would need a container job instead.

## The plan

1. The map from the Directory (`history_rewrite::replacement_map`, setting
   `privacy:replacements`, a JSON list of `[real, placeholder]` pairs), set by the owner; until
   it is, the plan refuses. And the public repo's runtime deny-list (`privacy::rules`, built from
   the instance records, people and the platform's own ids on every call, never kept, less the
   platform's vocabulary and the owner's exempt list, plus the owner's private extra terms:
   privacy-lists.md), which every placeholder must also stay clear of.
2. The whole history of main from Artifacts, one fetch with no haves. A tag would keep the old
   history reachable, so tags are refused.
3. `history::rewrite`: commits in order, parents first. For each commit, its tree rewritten
   (text files' contents and every file and directory name; a binary file, with a NUL in its
   first 8000 bytes, is never changed), its parents mapped, its message rewritten. Author,
   committer, dates, encoding and other headers are kept as they are: identities are exempt. A
   signature is dropped from a commit that changes. Replacement is left to right, longest string
   first. Objects nothing changes keep their ids, so the early commits before any string keep
   theirs and the new pack carries only new objects.
4. The proofs, all counted while rewriting:
   - **No denied string** in any rewritten commit: every blob reachable from the new tip (each
     scanned once), every name and every message, scanned for every real string of the map
     (anywhere, ignoring ASCII case) and for every term of the runtime deny-list (matched as
     the boundary matches it: ignoring case, on word boundaries). A deny-list term the map does
     not replace is residue too. Any hit refuses, by where it is (text files, binary files,
     names, messages), never what it is; the answer gives the deny-list's size only.
   - **The tree is main's**: the new tip's tree id equals the current main's. If the tree still
     holds a string, the plan refuses: scrub the tree and land that first.
5. The new objects as a pack (deflated) in the private bucket, `history-rewrite/plans/<old>-<new>.pack`.
6. The approval, with the summary.

The plan is deterministic: the same main and map give the same new tip.

## The apply

Each step checks where things stand first, so calling apply again resumes a run that stopped.

1. Main on Artifacts must be the planned old tip, or (resuming) the new tip. Anything else is
   refused: plan again.
2. Landings pause (`land::pause`, the Lander's `paused` setting). Refused while any landing other
   than a deploy is live: let them land or cancel them. While paused, new landings are refused
   and the merge lock is not given.
3. The approval is spent once; the same caller resumes a spent one.
4. The plan's pack from the bucket, checked against the approved SHA-256.
5. The mirror brought forward to the old tip, so GitHub holds every object the new history
   shares with the old.
6. The backup: a git bundle of the whole old history, `history-rewrite/backups/<old>.bundle`, in
   the private bucket, before anything moves.
7. Main moved on Artifacts in one receive-pack: the pack and the update `old → new`, which
   Artifacts refuses if main is no longer `old` (compare-and-swap).
8. The mirror force-pushed the same way, `old → new` with the same pack. A refusal (a ruleset)
   is answered with GitHub's own reason and what to do; main on Artifacts stays rewritten and
   landings stay paused until a later call finishes.
9. Every `claude/` and `codex/` branch on Artifacts deleted: they are based on the old history.
10. An audit line (`"audit":"history_rewrite"`, commits only) and the policy log's record.
11. Landings resume. A run that stops before main moved resumes landings at once; one that
    stops after leaves them paused.

The bucket is made private (`r2::require_private_bucket`) with a lifecycle rule deleting
everything under `history-rewrite/` after 30 days (`r2::ensure_expiry`).

## What the rewrite does not reach

- **GitHub keeps the old commits** reachable by id: in forks, in pull request refs
  (`refs/pull/*`), and in cached views (commit pages, compare and blame). The owner files a
  GitHub Support request to purge them, naming the repository and the old tip, once apply has
  run, and removes any forks they control.
- **Clones** keep the old history: every checkout fetches afresh (`git fetch` and
  `git reset --hard origin/main`, or a new clone). Agents' branches based on the old history are
  deleted; `branch_push` refuses a bundle whose base is not on the new main, and the Lander finds
  no common history for a branch made before the rewrite.
- **The Lander's notes** (`refs/notes/land`) name old commit ids; the changelog and earlier
  approvals do too. They hold no file content.
- **Artifacts** keeps the old objects until it collects them; nothing references them.

## Owner steps

1. Land the scrub of the current tree first, then make sure no landing is live.
2. Add any private term no record holds (legal name, aliases, path words) to the extra-terms
   list (`privacy_terms_set`, privacy-lists.md), so the proof looks for it too. Set the
   replacement map in the Directory (`privacy:replacements`), covering every deny-list term the
   history holds, extra terms included.
3. Call `source_history_rewrite_plan`. Check it answers `applies: true`, `denied_hits: 0` and
   `tree.equal: true`; note `old_tip`, `new_tip` and `map_digest`.
4. Disable the GitHub rulesets (and branch protection) that block force-pushes to main.
5. Approve the plan on the console's Approvals tab with the passkey, checking the tips and the
   digest.
6. Call `source_history_rewrite_apply {"plan": "<approval id>"}` within ten minutes. If it
   stops, read its reason and call it again.
7. Re-enable the rulesets. File the GitHub Support purge request. Re-clone everywhere.

## Files

- `src/core/src/history.rs`: the store, the rules, the rewrite, the pack writer and the bundle.
- `src/capabilities/src/history_rewrite.rs`: the tools, the approval, the apply.
- `src/capabilities/src/land.rs`: `pause`, `resume`.
- `src/core/src/r2.rs`: the expiry rule.
- `src/core/src/approval_grant.rs`, `src/capabilities/src/grants.rs`: the never-list.
- `tests/smoke/history.rs`: a fake repository with made-up strings.
