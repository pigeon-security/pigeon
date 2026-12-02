# The public repo's privacy boundary and the owner's private lists

Status: **built** on `claude/privacy-lists`.

## The boundary

`main` is mirrored to a public GitHub repository (AGENTS.md › Public repo). `branch_push`, the
Lander's gate, `privacy_check` and the history rewrite's proof (history-rewrite.md) all scan with
the same deny-list, `capabilities::privacy::rules`, built at run time on every call from what
the platform holds and never written down:

| Source | Kind | What may drop it |
| --- | --- | --- |
| Instance ids, people's display names in full, email addresses, 32-hex and UUID ids, the platform's own account, Secrets Store, GitHub App and OAuth client ids | fixed | only the built-in platform names and short strings (`privacy::exempt_term`) |
| Records' zones and domains, accounts, buckets, connection names, provider ids | named | also: being exactly a platform identifier |
| Each word of a person's name, each part of a namespaced id, records' Worker, repository and project names, other values with an `@` | words | also: the platform's vocabulary, the owner's exempt list |
| The owner's extra terms | extra | nothing |

Every term matches ignoring ASCII case, on word boundaries. A refusal names `file:line (kind)`,
never the text.

## The platform's vocabulary

A word that only came from a record's name (a person's name holding a component's name, a
template a site record names) used to become a term and refuse ordinary changes. The vocabulary
(`privacy::Vocabulary`) is derived at run time, so no word is written down for it: everything
the Workers map the platform was built with names (`ci/workers.toml`: Workers, scripts,
directories and path patterns, queues, container classes) and the templates a record may name
(`instances::record::HOME_TEMPLATES`). A word-derived term made only of those words (digits
aside), or exactly one of those identifiers (or `<id>@<n>`), is dropped. A named term is
dropped only when exactly a platform identifier. Fixed terms never are.

## The owner's private lists

Two lists in the Directory, never in the repository: settings `privacy:exempt` and
`privacy:terms`, JSON arrays of lowercase strings.

- **Exempt**: generic words the owner allows. It drops word-derived terms only. An entry that
  exactly equals a whole record identifier (an instance id, a person's full name, an account,
  bucket, connection, domain or address) is refused, and would not drop it anyway.
- **Extra terms**: private terms no record holds (a legal name, aliases, family names, words of
  object paths), at least three characters and not a platform name. Denied like any other term
  everywhere the deny-list is used, the history rewrite's proof included.

| Tool | What |
| --- | --- |
| `privacy_exempt_set {term, remove?}` | Proposes adding (or removing) an exempt word |
| `privacy_terms_set {term, remove?}` | Proposes adding (or removing) an extra term |
| `privacy_lists_apply {plan}` | Makes an approved change; runs by itself on approval |
| `privacy_lists_status {hashes?}` | Counts: entries of each list, deny-list size, vocabulary size; with `hashes`, the exempt entries' SHA-256 prefixes |

To remove, `sha256` (a prefix of at least 8 hex characters, as the status shows it) may stand
for the term.

### Approval kind `privacy_list`

- Each proposal creates an approval of kind `privacy_list` whose approver is the home
  instance's owner who asked: only their passkey approves it.
- Never delegated: the kind is in `approval_grant::NEVER_KINDS`, the tools in `NEVER`, and
  apply refuses a record decided under a grant or by anyone else.
- Its payload, which the digest covers: the list, add or remove, the entry's SHA-256 and its
  length. The summary shows the list, a 12-character SHA-256 prefix and the length. No
  approval, answer or log line shows a term.
- An added term waits in the Directory (`privacy:pending:<sha256>`, a day) until the approval
  runs; apply checks it against the approved SHA-256, checks the refusals again, writes the list
  and clears it.

## Owner steps

1. Find what blocks: `privacy_check {"branch": …}` names `file:line (kind)`.
2. A generic word the vocabulary does not cover: ask an agent to call `privacy_exempt_set
   {"term": "<word>"}`, then approve "Privacy list change" on the console's Approvals tab with
   your passkey. If it is refused as a whole record identifier, rename that record instead.
3. Private terms no record holds (legal name, aliases, family names, path words): ask for
   `privacy_terms_set {"term": "<term>"}` for each, and approve each with your passkey.
4. `privacy_lists_status` confirms the counts.

## Files

- `src/core/src/privacy.rs`: `Sources`, `Vocabulary`, `Lists`, `Rules::derive`, `add_refusal`.
- `src/capabilities/src/privacy.rs`: the sources from the Directory, the vocabulary, the lists.
- `src/capabilities/src/privacy_lists.rs`: the tools and the approval.
- `src/core/src/approval_grant.rs`: the never-list.
- `tests/smoke/privacy.rs`: made-up words only.
