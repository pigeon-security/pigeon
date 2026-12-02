//! Rewriting the source repository's whole history with the owner's passkey
//! (docs/plans/history-rewrite.md). `source_history_rewrite_plan` rewrites a copy of main's
//! history with the private replacement map ([`pigeon_core::history`]), proves no denied string
//! is left in any rewritten commit and that the new tip's tree is main's own tree, keeps the new
//! objects in a private bucket and asks the owner to approve old tip, new tip and the map's
//! digest. `source_history_rewrite_apply`, once approved, pauses landings, backs the old history
//! up, moves main by compare-and-swap, force-pushes the mirror, deletes the agents' stale
//! branches, writes an audit line and resumes landings. Calling apply again resumes it.
//!
//! The map never leaves the platform: the approval holds its digest, and every answer counts.

use pigeon_core::approval::{self, Kind as ApprovalKind, Record, State};
use pigeon_core::artifacts::Access;
use pigeon_core::git::{self, Remote, Update, ZERO};
use pigeon_core::history::{self, APPLY_TOOL, KIND, PLAN_TOOL, Rules, Store};
use pigeon_core::mcp::Tool;
use pigeon_core::policy::{Answer, Decision, Kind as PolicyKind};
use pigeon_core::{r2, secrets_store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worker::{Env, Error, Result, console_log};

use crate::Context;
use crate::land::merge::Session;
use crate::membership::{self, Role};
use crate::mirror::{Copy, Source};
use crate::users::{User, directory, person_of};

/// How long a plan waits for the owner: a day.
const PENDING_MS: i64 = 24 * 3_600_000;
/// Where the plan's pack and the backups are kept in the bucket, and for how long: 30 days.
pub const PREFIX: &str = "history-rewrite/";
pub const MAX_AGE_SECS: u64 = 30 * 24 * 3600;
/// The bucket's lifecycle rule that deletes them.
pub const RULE: &str = "pigeon-history-rewrite-30d";
/// The Directory setting the replacement map is read from: a JSON array of
/// `[real, placeholder]` pairs, set by the owner. Never committed. What must be absent is the
/// map's real strings and the runtime deny-list ([`crate::privacy::rules`]).
pub const MAP_SETTING: &str = "privacy:replacements";
/// The branch namespaces whose branches are deleted once main is rewritten.
pub const STALE: [&str; 2] = ["refs/heads/claude/", "refs/heads/codex/"];

/// Where the history lives, beyond the mirror's source and copy.
#[derive(Clone)]
pub struct Settings {
    /// The branch rewritten, such as `main`.
    pub branch: String,
    /// A private R2 bucket in the platform's account, for the plan's pack and the backups.
    pub bucket: String,
}

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: PLAN_TOOL,
            description: "Plan rewriting the source repository's whole history with the private \
                replacement map: every commit's files, file names and message (authors, \
                committers and dates kept). Run it after main's tree has been scrubbed: it \
                refuses unless the new tip's tree is main's tree, and unless no denied string \
                is left in any rewritten commit. Answers old tip, new tip and counts, never a \
                string, and asks the instance owner to approve with their passkey. Nothing \
                moves until source_history_rewrite_apply.",
            input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        },
        Tool {
            name: APPLY_TOOL,
            description: "Apply an approved source_history_rewrite_plan: pause landings, back the \
                old history up privately for 30 days, move main from the planned old tip to the \
                new one (refused if main moved), force-push the GitHub mirror, delete the claude/ \
                and codex/ branches, resume landings. Calling again resumes a run that stopped. \
                GitHub refuses the force-push while a ruleset protects main: the owner disables \
                it, then calls again. Only the owner runs this.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": { "plan": { "type": "string", "description": "The plan's approval id." } },
                "required": ["plan"],
            }),
        },
    ]
}

/// The person a call is made for, who must own the home instance (or be an admin).
async fn owner<'a>(cx: &'a Context<'a>) -> Result<&'a User> {
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("Rewriting history needs a person: the home instance's owner."))?;
    membership::require(cx.env, person, None, Role::Owner)
        .await
        .map_err(|e| {
            bad(format!(
                "Rewriting history needs the home instance's owner: {e}"
            ))
        })?;
    Ok(person)
}

/// The replacement map, each real string with its placeholder: from the Directory
/// ([`MAP_SETTING`]). Never answered, logged or committed.
pub async fn replacement_map(env: &Env) -> Result<Vec<(String, String)>> {
    let kept = directory(env, "setting.get", json!({ "key": MAP_SETTING })).await?;
    // `setting.get` answers the stored string itself (or null).
    let text = kept
        .as_str()
        .or_else(|| kept["value"].as_str())
        .map(str::to_string);
    let value: Value = match text {
        Some(t) => serde_json::from_str(&t).map_err(|_| bad("the replacement map is not JSON"))?,
        None if kept["value"].is_array() => kept["value"].clone(),
        None => {
            return Err(bad(
                "there is no replacement map yet: the owner sets it in the Directory (privacy:replacements)",
            ));
        }
    };
    parse_map(&value).map_err(bad)
}

/// A map as `[[real, placeholder], ...]`. Pure.
pub fn parse_map(value: &Value) -> std::result::Result<Vec<(String, String)>, String> {
    let pairs = value
        .as_array()
        .ok_or("the replacement map is not a list")?;
    pairs
        .iter()
        .enumerate()
        .map(|(i, p)| match p.as_array().map(Vec::as_slice) {
            Some([Value::String(f), Value::String(t)]) => Ok((f.clone(), t.clone())),
            _ => Err(format!(
                "pair {i} of the replacement map is not [real, placeholder]"
            )),
        })
        .collect()
}

/// The approval's payload: what the owner signs. Names commits, counts and digests only.
#[allow(clippy::too_many_arguments)]
pub fn payload(
    repo: &str,
    branch: &str,
    o: &history::Outcome,
    map_digest: &str,
    pack_key: &str,
    pack_sha256: &str,
) -> Value {
    json!({
        "repo": repo,
        "branch": branch,
        "old_tip": o.old_tip,
        "new_tip": o.new_tip,
        "map_digest": map_digest,
        "pack_key": pack_key,
        "pack_sha256": pack_sha256,
        "pack_bytes": o.pack.len(),
        "commits": o.commits,
        "commits_rewritten": o.commits_rewritten,
    })
}

/// The approval's digest of `payload` for `subject`.
pub fn digest(subject: &str, payload: &Value) -> String {
    approval::payload_digest(&ApprovalKind::Other(KIND.into()), subject, payload)
}

/// What the owner reads on the Approvals tab: commits and counts, never a string.
pub fn summary_lines(payload: &Value) -> Vec<String> {
    let s = |k: &str| payload[k].as_str().unwrap_or_default().to_string();
    let n = |k: &str| payload[k].as_u64().unwrap_or(0);
    vec![
        format!(
            "Rewrite the whole history of {} {}: {} of {} commits change (file contents, file \
             names and messages; authors, committers and dates kept).",
            s("repo"),
            s("branch"),
            n("commits_rewritten"),
            n("commits")
        ),
        format!("Old tip {}, new tip {}.", s("old_tip"), s("new_tip")),
        format!(
            "Replacement map sha256 {}. No denied string is left in any rewritten commit, and \
             the new tip's tree is the current tree.",
            s("map_digest")
        ),
        "Apply pauses landings, keeps a private backup of the old history for 30 days, moves \
         main only if it is still the old tip, force-pushes the GitHub mirror and deletes the \
         claude/ and codex/ branches."
            .into(),
        "GitHub keeps old commits reachable by id, in forks, pull request refs and caches until \
         GitHub Support purges them: file that request after apply."
            .into(),
    ]
}

/// Why a plan of `o` must not be asked for, if it must not. Pure.
pub fn refusal(o: &history::Outcome) -> Option<String> {
    if o.residue.total() > 0 {
        return Some(format!(
            "denied strings would remain in the rewritten history ({} in text files, {} in \
             binary files, {} in file names, {} in commit messages): extend the replacement map \
             (case counts) and plan again",
            o.residue.files, o.residue.binary_files, o.residue.names, o.residue.messages
        ));
    }
    if o.old_tree != o.new_tree {
        return Some(
            "main's current tree still holds strings the map replaces: the tree must be \
             scrubbed (and landed) first, then plan again"
                .into(),
        );
    }
    if o.old_tip == o.new_tip {
        return Some("nothing in the history changes: there is nothing to rewrite".into());
    }
    None
}

fn bucket(s: &Settings) -> r2::Bucket {
    r2::Bucket {
        name: s.bucket.clone(),
        jurisdiction: None,
    }
}

/// The key of the plan's pack and of a backup.
pub fn pack_key(old: &str, new: &str) -> String {
    format!("{PREFIX}plans/{old}-{new}.pack")
}
pub fn backup_key(old: &str) -> String {
    format!("{PREFIX}backups/{old}.bundle")
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The bucket, made when missing, checked private, with its 30-day rule.
async fn ready_bucket(cx: &Context<'_>, s: &Settings) -> Result<r2::Bucket> {
    let b = bucket(s);
    r2::ensure_bucket(cx.account, &b).await?;
    r2::require_private_bucket(cx.account, &b).await?;
    r2::ensure_expiry(cx.account, &b, RULE, PREFIX, MAX_AGE_SECS).await?;
    Ok(b)
}

/// `error` with `url` taken out: no answer shows where the repository is.
fn hide(error: Error, url: &str) -> Error {
    let text = error.to_string();
    if url.is_empty() {
        return bad(text);
    }
    bad(text.replace(url, "<remote>"))
}

/// The whole history of `branch` from Artifacts, as one pack, and its tip.
async fn whole_history(
    cx: &Context<'_>,
    source: &Source,
    branch: &str,
) -> Result<(String, Vec<u8>, Vec<String>)> {
    let session = Session::open(cx.account, &source.namespace, &source.repo, Access::Read).await?;
    let url = session.remote.url.clone();
    let work = async {
        let refs = git::refs(&session.remote, "git-upload-pack").await?;
        let main = refs
            .refs
            .get(&format!("refs/heads/{branch}"))
            .cloned()
            .ok_or_else(|| bad(format!("the repository has no {branch}")))?;
        let tags: Vec<String> = refs
            .refs
            .keys()
            .filter(|r| r.starts_with("refs/tags/"))
            .cloned()
            .collect();
        let got = git::fetch(
            &session.remote,
            &refs.caps,
            std::slice::from_ref(&main),
            &[],
        )
        .await?;
        Ok((main, got.pack, tags))
    }
    .await
    .map_err(|e| hide(e, &url));
    session.close().await;
    work
}

/// `source_history_rewrite_plan`.
pub async fn plan(cx: &Context<'_>, source: &Source, s: &Settings, args: &Value) -> Result<Value> {
    if args.as_object().is_some_and(|o| !o.is_empty()) {
        return Err(bad("source_history_rewrite_plan takes no arguments"));
    }
    let caller = cx
        .caller
        .ok_or_else(|| bad("Planning needs a known caller."))?;
    let person = owner(cx).await?;
    let map = replacement_map(cx.env).await?;
    // The map's own strings, and the public repo's runtime deny-list (A's boundary), which
    // must be just as absent from the rewritten history.
    let deny = crate::privacy::rules(cx.env).await?;
    let rules = Rules::new(&map, &[])
        .and_then(|r| r.with_privacy(&map, deny))
        .map_err(bad)?;
    let (main, pack, tags) = whole_history(cx, source, &s.branch).await?;
    if !tags.is_empty() {
        return Err(bad(format!(
            "the repository has {} tag(s); a tag keeps the old history reachable, and this tool \
             does not move tags",
            tags.len()
        )));
    }
    let outcome = {
        let mut store = Store::open(&pack, history::CACHE_BYTES).map_err(bad)?;
        history::rewrite(&mut store, &main, &rules).map_err(bad)?
    };
    drop(pack);
    let mut answer = json!({
        "old_tip": outcome.old_tip,
        "new_tip": outcome.new_tip,
        "commits": outcome.commits,
        "commits_rewritten": outcome.commits_rewritten,
        "files_rewritten": outcome.files_rewritten,
        "trees_rewritten": outcome.trees_rewritten,
        "residue": outcome.residue,
        "denied_hits": outcome.residue.total(),
        "deny_list_terms": rules.privacy_terms(),
        "tree": { "main": outcome.old_tree, "rewritten": outcome.new_tree,
                  "equal": outcome.old_tree == outcome.new_tree },
        "pack": { "bytes": outcome.pack.len(), "objects": outcome.pack_objects },
    });
    if let Some(why) = refusal(&outcome) {
        answer["applies"] = json!(false);
        answer["refused"] = json!(why);
        return Ok(answer);
    }
    let b = ready_bucket(cx, s).await?;
    let key = pack_key(&outcome.old_tip, &outcome.new_tip);
    let pack_sha = sha256_hex(&outcome.pack);
    let repo = format!("{}/{}", source.namespace, source.repo);
    let map_digest = Rules::digest(&map);
    let payload = payload(&repo, &s.branch, &outcome, &map_digest, &key, &pack_sha);
    r2::put(
        cx.account,
        &b,
        &key,
        "application/x-git-packed-objects",
        outcome.pack,
    )
    .await?;
    let lines = summary_lines(&payload);
    let made = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": KIND,
            "subject": repo,
            "digest": digest(&repo, &payload),
            "summary": { "title": "History rewrite plan", "plan": lines },
            "payload": payload,
            "caller_id": caller.user.id,
            "approver_id": person.id,
            "pending_ms": PENDING_MS,
        }),
    )
    .await?;
    answer["applies"] = json!(true);
    answer["map_digest"] = json!(map_digest);
    answer["plan"] = json!(lines);
    answer["approval"] = made["record"]["id"].clone();
    answer["waits_until_ms"] = made["record"]["expires_ms"].clone();
    answer["note"] = json!(
        "Nothing moves until the owner approves this plan with their passkey on the console's \
         Approvals tab and then calls source_history_rewrite_apply {plan: <this approval>}. \
         Disable GitHub rulesets that block force-pushes to main before applying."
    );
    Ok(answer)
}

/// Where main stands against a plan. Pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Main {
    /// Still the old tip: the rewrite has not moved it.
    Old,
    /// Already the new tip: moved by an earlier run.
    New,
    /// Anything else: main moved since the plan.
    Moved,
}

pub fn main_against(main: Option<&str>, old: &str, new: &str) -> Main {
    match main {
        Some(m) if m == old => Main::Old,
        Some(m) if m == new => Main::New,
        _ => Main::Moved,
    }
}

/// The compare-and-swap update of `branch` from `old` to `new`.
pub fn cas(branch: &str, old: &str, new: &str) -> Update {
    Update {
        name: format!("refs/heads/{branch}"),
        old: old.into(),
        new: new.into(),
    }
}

/// The deletes of every branch under [`STALE`] in `refs`. Pure.
pub fn stale_deletes(refs: &std::collections::BTreeMap<String, String>) -> Vec<Update> {
    refs.iter()
        .filter(|(name, _)| STALE.iter().any(|p| name.starts_with(p)))
        .map(|(name, sha)| Update {
            name: name.clone(),
            old: sha.clone(),
            new: ZERO.into(),
        })
        .collect()
}

/// Whether `status` (report-status lines) says `name` was updated; else the remote's reason.
pub fn updated(status: &[String], name: &str) -> std::result::Result<(), String> {
    if status.iter().any(|l| l == &format!("ok {name}")) {
        return Ok(());
    }
    Err(status
        .iter()
        .find_map(|l| l.strip_prefix(&format!("ng {name} ")).map(str::to_string))
        .unwrap_or_else(|| "no status for the ref".into()))
}

/// What the owner is told when GitHub refuses the force-push. Pure.
pub fn github_refusal(why: &str) -> String {
    format!(
        "GitHub refused the force-push of main: {why}. Main on Artifacts is already rewritten \
         and landings stay paused. If a ruleset or branch protection blocks force-pushes to \
         main, disable it (the repository's Settings, Rules), then call \
         source_history_rewrite_apply again: it resumes here."
    )
}

/// `source_history_rewrite_apply`.
pub async fn apply(
    cx: &Context<'_>,
    source: &Source,
    s: &Settings,
    copy_url: &str,
    token_binding: &str,
    args: &Value,
) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("Applying needs a known caller."))?;
    let id = crate::arg(args, "plan")?;
    let got = directory(cx.env, "approval.get", json!({ "id": id })).await?;
    let record: Record = serde_json::from_value(got)
        .map_err(|_| bad(format!("There is no history rewrite approval {id}.")))?;
    if record.kind != ApprovalKind::Other(KIND.into()) {
        return Err(bad(format!("There is no history rewrite approval {id}.")));
    }
    let person = owner(cx).await?;
    if record.approver_id.as_deref() != Some(person.id.as_str())
        || record.delegated_by_grant.is_some()
    {
        return Err(bad(
            "This history rewrite was not approved by you with your passkey; nothing runs.",
        ));
    }
    if record.digest != digest(&record.subject, &record.payload) {
        return Err(bad(
            "The approval's plan is not the one approved; nothing runs.",
        ));
    }
    let p = &record.payload;
    let field = |k: &str| {
        p[k].as_str()
            .map(str::to_string)
            .ok_or_else(|| bad(format!("the approval has no {k}")))
    };
    let (old, new, key, pack_sha, branch) = (
        field("old_tip")?,
        field("new_tip")?,
        field("pack_key")?,
        field("pack_sha256")?,
        field("branch")?,
    );
    if record.subject != format!("{}/{}", source.namespace, source.repo) || branch != s.branch {
        return Err(bad("The approval is for another repository."));
    }
    match record.state {
        State::Approved | State::Used if record.caller_id == caller.user.id => {}
        State::Pending => {
            return Err(bad(format!(
                "Approval {id} waits for the owner's passkey on the console's Approvals tab."
            )));
        }
        _ => {
            return Err(bad(format!(
                "Approval {id} cannot run: it is {} (or another caller's).",
                record.state.name()
            )));
        }
    }
    let main_ref = format!("refs/heads/{branch}");
    let mut steps: Vec<Value> = Vec::new();

    // 1. Main must still be the old tip (or, resuming, the new one).
    let read = Session::open(cx.account, &source.namespace, &source.repo, Access::Read).await?;
    let read_url = read.remote.url.clone();
    let refs = git::refs(&read.remote, "git-upload-pack")
        .await
        .map_err(|e| hide(e, &read_url));
    read.close().await;
    let at = main_against(refs?.refs.get(&main_ref).map(String::as_str), &old, &new);
    if at == Main::Moved {
        return Err(bad(format!(
            "{branch} moved since the plan: it is neither the planned old tip nor the new one. \
             Nothing was changed; plan again."
        )));
    }

    // 2. Pause landings: refused while a landing other than a deploy is live.
    let paused = crate::land::pause(cx.env, &format!("history rewrite {id}"), &person.name).await?;
    if paused["paused"] != true {
        return Err(bad(format!(
            "Landings are in flight ({}); let them land or cancel them (land_cancel), then call \
             apply again. Nothing was changed.",
            paused["live"]
        )));
    }
    steps.push(json!({ "step": "pause landings", "outcome": "paused" }));

    // 3. Spend the approval, once: a later call resumes as the same caller.
    if record.state == State::Approved {
        let taken = directory(
            cx.env,
            "approval.take",
            json!({ "id": id, "digest": record.digest, "caller_id": caller.user.id }),
        )
        .await?;
        if let Some(why) = taken["refused"].as_str() {
            crate::land::resume(cx.env).await?;
            return Err(bad(format!("The plan does not run: {why}.")));
        }
    }

    let result = run(
        cx,
        source,
        s,
        copy_url,
        token_binding,
        &old,
        &new,
        &key,
        &pack_sha,
        at,
        &mut steps,
    )
    .await;
    let (outcome, resume) = match &result {
        Ok(()) => ("rewritten", true),
        // Before main moved, landings may go on; after, they wait for the run to finish.
        Err(_) => (
            "stopped",
            at == Main::Old && !steps.iter().any(|st| st["step"] == "move main"),
        ),
    };
    if resume {
        crate::land::resume(cx.env).await?;
        steps.push(json!({ "step": "resume landings", "outcome": "resumed" }));
    }
    audit(cx, &person.name, id, &old, &new, outcome, &result).await?;
    match result {
        Ok(()) => Ok(json!({
            "outcome": "rewritten",
            "old_tip": old,
            "new_tip": new,
            "steps": steps,
            "next": "File a GitHub Support request to purge the old commits' cached views and \
                     pull request refs, and tell every clone to fetch afresh (docs/plans/history-rewrite.md).",
        })),
        Err(e) => Err(bad(format!(
            "{e} (steps done: {}). Call source_history_rewrite_apply again to resume.",
            serde_json::to_string(&steps).unwrap_or_default()
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    cx: &Context<'_>,
    source: &Source,
    s: &Settings,
    copy_url: &str,
    token_binding: &str,
    old: &str,
    new: &str,
    key: &str,
    pack_sha: &str,
    at: Main,
    steps: &mut Vec<Value>,
) -> Result<()> {
    let b = ready_bucket(cx, s).await?;
    let pack = r2::get(cx.account, &b, key)
        .await?
        .ok_or_else(|| bad("the plan's pack is gone (kept 30 days): plan again"))?;
    if sha256_hex(&pack) != pack_sha {
        return Err(bad("the plan's pack is not the one approved: plan again"));
    }
    let token = secrets_store::read(&cx.env.secret_store(token_binding)?)
        .await?
        .ok_or_else(|| bad(format!("`{token_binding}` is not set in the Secrets Store")))?;
    let copy = Copy {
        url: copy_url.into(),
        token,
    };

    let write = Session::open(cx.account, &source.namespace, &source.repo, Access::Write).await?;
    let url = write.remote.url.clone();
    let work = async {
        if at == Main::Old {
            // 4. The mirror up to the old tip first, so it holds every object the new history
            // shares with the old.
            crate::mirror::mirror(cx.account, source, &copy).await?;
            steps.push(json!({ "step": "mirror up to the old tip", "outcome": "done" }));
            // 5. The backup, before anything moves.
            let bkey = backup_key(old);
            if r2::list(cx.account, &b, &bkey).await?.iter().any(|k| k == &bkey) {
                steps.push(json!({ "step": "backup", "outcome": "already kept", "key": bkey }));
            } else {
                let refs = git::refs(&write.remote, "git-upload-pack").await?;
                let got =
                    git::fetch(&write.remote, &refs.caps, &[old.to_string()], &[]).await?;
                let main_ref = format!("refs/heads/{}", s.branch);
                let bundle = history::bundle(old, &main_ref, &got.pack);
                let bytes = bundle.len();
                r2::put(cx.account, &b, &bkey, "application/x-git-bundle", bundle).await?;
                steps.push(json!({ "step": "backup", "outcome": "kept", "key": bkey, "bytes": bytes, "days": 30 }));
            }
            // 6. Main, compare-and-swap from the old tip.
            let caps = git::refs(&write.remote, "git-receive-pack").await?.caps;
            let status = git::push(&write.remote, &caps, &[cas(&s.branch, old, new)], &pack).await?;
            updated(&status, &format!("refs/heads/{}", s.branch)).map_err(|why| {
                bad(format!(
                    "Artifacts refused moving {} (it moved since the check?): {why}",
                    s.branch
                ))
            })?;
            steps.push(json!({ "step": "move main", "outcome": "moved", "from": old, "to": new }));
        } else {
            steps.push(json!({ "step": "move main", "outcome": "already moved" }));
        }

        // 7. The mirror, force-pushed.
        let to = Remote {
            url: copy.url.clone(),
            authorization: format!(
                "Basic {}",
                git::base64(format!("x-access-token:{}", copy.token).as_bytes())
            ),
        };
        let theirs = git::refs(&to, "git-receive-pack")
            .await
            .map_err(|e| bad(github_refusal(&e.to_string())))?;
        let main_ref = format!("refs/heads/{}", s.branch);
        match theirs.refs.get(&main_ref).map(String::as_str) {
            Some(m) if m == new => {
                steps.push(json!({ "step": "force-push the mirror", "outcome": "already there" }));
            }
            Some(m) if m == old => {
                let status = git::push(&to, &theirs.caps, &[cas(&s.branch, old, new)], &pack)
                    .await
                    .map_err(|e| bad(github_refusal(&e.to_string())))?;
                if let Err(why) = updated(&status, &main_ref) {
                    // The mirror may have run on the push event meanwhile.
                    let again = git::refs(&to, "git-receive-pack").await?;
                    if again.refs.get(&main_ref).map(String::as_str) != Some(new) {
                        return Err(bad(github_refusal(&why)));
                    }
                }
                steps.push(json!({ "step": "force-push the mirror", "outcome": "pushed" }));
            }
            other => {
                return Err(bad(github_refusal(&format!(
                    "the mirror's {} is {}, neither the old tip nor the new one",
                    s.branch,
                    other.unwrap_or("missing")
                ))));
            }
        }

        // 8. The agents' branches: based on the old history, they are deleted.
        let refs = git::refs(&write.remote, "git-receive-pack").await?;
        let deletes = stale_deletes(&refs.refs);
        if deletes.is_empty() {
            steps.push(json!({ "step": "delete stale branches", "outcome": "none left" }));
        } else {
            let status = git::push(&write.remote, &refs.caps, &deletes, &[]).await?;
            let refused = deletes
                .iter()
                .filter(|d| updated(&status, &d.name).is_err())
                .count();
            if refused > 0 {
                return Err(bad(format!(
                    "Artifacts refused deleting {refused} of {} stale branches",
                    deletes.len()
                )));
            }
            steps.push(json!({ "step": "delete stale branches", "outcome": "deleted", "count": deletes.len() }));
        }
        Ok(())
    }
    .await
    .map_err(|e| hide(e, &url));
    write.close().await;
    work
}

/// One audit line, and the policy log's record of the run: commits only.
async fn audit(
    cx: &Context<'_>,
    by: &str,
    id: &str,
    old: &str,
    new: &str,
    outcome: &str,
    result: &Result<()>,
) -> Result<()> {
    console_log!(
        "{}",
        json!({ "audit": "history_rewrite", "approval": id, "old": old, "new": new,
                "outcome": outcome, "ok": result.is_ok() })
    );
    let req = crate::policy::request(by, PolicyKind::CallTool, APPLY_TOOL);
    let a = Answer {
        decision: Decision::Allow,
        rule: None,
        reason: format!("approval {id}: history {outcome}, main {old} to {new}"),
        needs: None,
    };
    crate::policy::record(cx.env, "history_rewrite", &req, &a, None).await
}
