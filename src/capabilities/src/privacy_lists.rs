//! The owner's two private lists for the public repo's boundary (docs/plans/privacy-lists.md),
//! kept in the Directory, never in the repository:
//!
//! - **exempt**: generic words the owner allows, dropped from the deny-list's word-derived terms
//!   (the words of people's names, the parts of namespaced ids, the records' Worker and
//!   repository names). Never a whole record identifier: an instance id, a person's full name,
//!   an account id, a bucket, connection, domain or address stays denied.
//! - **terms**: private terms the owner adds (a legal name, aliases, family names, words of
//!   object paths), denied exactly like the records' own by `branch_push`, the Lander,
//!   `privacy_check` and the history rewrite's proof.
//!
//! `privacy_exempt_set` and `privacy_terms_set` each propose one change; the instance owner
//! approves it with their passkey (approval kind `privacy_list`, never under a grant), and
//! `privacy_lists_apply` makes it. No approval, answer or log shows a term: only its list, its
//! SHA-256 prefix and its length. `privacy_lists_status` answers counts.

use pigeon_core::approval::{self, Kind as ApprovalKind, Record, State};
use pigeon_core::mcp::Tool;
use pigeon_core::privacy::{
    self as core, APPLY_TOOL, EXEMPT_TOOL, LIST_KIND, List, STATUS_TOOL, TERMS_TOOL,
};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::Context;
use crate::membership::{self, Role};
use crate::users::{User, directory, person_of};

/// How long a proposal waits for the owner: a day.
const PENDING_MS: i64 = 24 * 3_600_000;
/// How long the lists are kept: until changed (a century).
const KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;
/// How many hex characters of a term's SHA-256 an approval or answer shows.
pub const SHOWN_HEX: usize = 12;
/// The shortest SHA-256 prefix that names an entry to remove.
const MIN_PREFIX: usize = 8;

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

fn set_schema(what: &str) -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "term": { "type": "string", "description": what },
            "sha256": { "type": "string", "description": "To remove: the entry's SHA-256 (hex, at least 8 characters, as privacy_lists_status shows it) instead of the term." },
            "remove": { "type": "boolean", "description": "Remove the entry instead of adding it. Default false." }
        }
    })
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: EXEMPT_TOOL,
            description: "Propose adding (or removing) a generic word to the owner's private \
                exempt list: a word the public repo's privacy check then allows where it only \
                came from a word of a record's name (a person's name, a namespaced id, a \
                Worker or repository name). A whole record identifier (an instance id, a \
                person's full name, an account id, a bucket, connection, domain or address) is \
                refused. The instance owner approves with their passkey; never delegated. The \
                list lives in the Directory; no answer or approval shows the term.",
            input_schema: set_schema("The word to exempt."),
        },
        Tool {
            name: TERMS_TOOL,
            description: "Propose adding (or removing) a private term (a name, an alias, a word \
                of an object path) to the owner's private extra-terms list: denied like the \
                records' own terms by branch_push, the Lander, privacy_check and the history \
                rewrite's proof. At least 3 characters, not a platform name. The instance owner \
                approves with their passkey; never delegated. No answer or approval shows the \
                term.",
            input_schema: set_schema("The term to deny."),
        },
        Tool {
            name: APPLY_TOOL,
            description: "Make an approved privacy_exempt_set or privacy_terms_set change. Runs \
                by itself once the owner approves; calling it again answers the same.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": { "plan": { "type": "string", "description": "The approval's id." } },
                "required": ["plan"],
            }),
        },
        Tool {
            name: STATUS_TOOL,
            description: "Read-only. How many entries the owner's private privacy lists hold \
                (exempt words, extra terms), the size of the deny-list and of the platform's \
                own vocabulary; with `hashes`, the exempt entries' SHA-256 prefixes. Never a \
                term.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": { "hashes": { "type": "boolean", "description": "Also the exempt entries' SHA-256 prefixes. Default false." } },
            }),
        },
    ]
}

/// The person a call is made for, who must own the home instance (or be an admin).
async fn owner<'a>(cx: &'a Context<'a>) -> Result<&'a User> {
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("The privacy lists are the owner's: the call needs a person."))?;
    membership::require(cx.env, person, None, Role::Owner)
        .await
        .map_err(|e| {
            bad(format!(
                "The privacy lists are the home instance's owner's: {e}"
            ))
        })?;
    Ok(person)
}

/// The Directory setting that holds an added term until its approval runs.
pub fn pending_key(sha256: &str) -> String {
    format!("privacy:pending:{sha256}")
}

/// The approval's payload: the list, the action, the term's SHA-256 and length. Never the term.
pub fn payload(list: List, remove: bool, sha256: &str, length: usize) -> Value {
    json!({
        "list": list.as_str(),
        "action": if remove { "remove" } else { "add" },
        "sha256": sha256,
        "length": length,
    })
}

/// The approval's subject: the list's setting.
pub fn subject(list: List) -> &'static str {
    list.setting()
}

/// The approval's digest of `payload` for `subject`.
pub fn digest(subject: &str, payload: &Value) -> String {
    approval::payload_digest(&ApprovalKind::Other(LIST_KIND.into()), subject, payload)
}

fn short(sha256: &str) -> &str {
    &sha256[..sha256.len().min(SHOWN_HEX)]
}

/// What the owner reads on the Approvals tab: the list, the action, a SHA-256 prefix and the
/// length. Never the term. Pure.
pub fn summary_lines(payload: &Value) -> Vec<String> {
    let list = payload["list"].as_str().unwrap_or_default();
    let what = match list {
        "exempt" => "the private exempt list (generic words the privacy check allows)",
        _ => "the private extra-terms list (terms the privacy check denies)",
    };
    let verb = if payload["action"] == "remove" {
        "Remove an entry from"
    } else {
        "Add an entry to"
    };
    vec![
        format!("{verb} {what}."),
        format!(
            "Entry sha256 {}…, {} characters. The term is never shown here.",
            short(payload["sha256"].as_str().unwrap_or_default()),
            payload["length"].as_u64().unwrap_or(0)
        ),
    ]
}

/// The entries of `entries` whose SHA-256 starts with `prefix` (lowercase hex). Pure.
pub fn matching<'a>(entries: &'a [String], prefix: &str) -> Vec<&'a String> {
    entries
        .iter()
        .filter(|e| core::term_digest(e).starts_with(prefix))
        .collect()
}

async fn put_list(env: &Env, list: List, entries: &[String]) -> Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": list.setting(), "value": serde_json::to_string(entries)?, "ttl_ms": KEPT_MS }),
    )
    .await?;
    Ok(())
}

/// `privacy_exempt_set` and `privacy_terms_set`: one change proposed, for the owner's passkey.
pub async fn propose(cx: &Context<'_>, list: List, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("Proposing needs a known caller."))?;
    let person = owner(cx).await?;
    let remove = args["remove"].as_bool().unwrap_or(false);
    let entries: Vec<String> = crate::privacy::list(cx.env, list)
        .await?
        .iter()
        .map(|e| core::normalize(e))
        .collect();
    let (sha, length) = match (args["term"].as_str(), args["sha256"].as_str()) {
        (Some(term), None) => {
            let t = core::normalize(term);
            if !remove {
                let sources = crate::privacy::sources(cx.env).await?;
                if let Some(why) = core::add_refusal(list, &t, &sources) {
                    return Err(bad(format!("Refused: {why}.")));
                }
            }
            (core::term_digest(&t), t.chars().count())
        }
        (None, Some(prefix)) if remove => {
            let prefix = prefix.trim().to_ascii_lowercase();
            if prefix.len() < MIN_PREFIX || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad(format!(
                    "`sha256` is at least {MIN_PREFIX} hex characters"
                )));
            }
            match matching(&entries, &prefix).as_slice() {
                [one] => (core::term_digest(one), one.chars().count()),
                [] => {
                    return Ok(
                        json!({ "applies": false, "note": "No entry of the list has that SHA-256." }),
                    );
                }
                _ => return Err(bad("More than one entry has that prefix: give more of it.")),
            }
        }
        _ => {
            return Err(bad(
                "give `term` (or, to remove, `sha256` with `remove: true`)",
            ));
        }
    };
    let present = entries.iter().any(|e| core::term_digest(e) == sha);
    if present != remove {
        return Ok(json!({
            "applies": false,
            "list": list.as_str(),
            "sha256": short(&sha),
            "note": if remove { "The entry is not on the list." } else { "The entry is already on the list." },
        }));
    }
    if !remove {
        // The term waits here, not in the approval, until the approval runs.
        let term = core::normalize(args["term"].as_str().unwrap_or_default());
        directory(
            cx.env,
            "setting.put",
            json!({ "key": pending_key(&sha), "value": term, "ttl_ms": PENDING_MS + 3_600_000 }),
        )
        .await?;
    }
    let payload = payload(list, remove, &sha, length);
    let subject = subject(list);
    let lines = summary_lines(&payload);
    let made = directory(
        cx.env,
        "approval.create",
        json!({
            "kind": LIST_KIND,
            "subject": subject,
            "digest": digest(subject, &payload),
            "summary": { "title": "Privacy list change", "plan": lines },
            "payload": payload,
            "caller_id": caller.user.id,
            "approver_id": person.id,
            "pending_ms": PENDING_MS,
        }),
    )
    .await?;
    Ok(json!({
        "applies": true,
        "list": list.as_str(),
        "action": if remove { "remove" } else { "add" },
        "sha256": short(&sha),
        "length": length,
        "plan": lines,
        "approval": made["record"]["id"],
        "waits_until_ms": made["record"]["expires_ms"],
        "note": "Nothing changes until the owner approves this on the console's Approvals tab \
                 with their passkey; then privacy_lists_apply makes the change by itself. \
                 approvals_status {id: <this approval>} says how it went.",
    }))
}

/// `privacy_lists_apply`: the approved change, made once.
pub async fn apply(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let caller = cx
        .caller
        .ok_or_else(|| bad("Applying needs a known caller."))?;
    let id = crate::arg(args, "plan")?;
    let got = directory(cx.env, "approval.get", json!({ "id": id })).await?;
    let record: Record = serde_json::from_value(got)
        .map_err(|_| bad(format!("There is no privacy list approval {id}.")))?;
    if record.kind != ApprovalKind::Other(LIST_KIND.into()) {
        return Err(bad(format!("There is no privacy list approval {id}.")));
    }
    let person = owner(cx).await?;
    if let Some(why) = approver_refusal(&record, &person.id) {
        return Err(bad(why));
    }
    let p = &record.payload;
    let list = p["list"]
        .as_str()
        .and_then(List::parse)
        .ok_or_else(|| bad("the approval names no list"))?;
    let remove = p["action"] == "remove";
    let sha = p["sha256"].as_str().unwrap_or_default().to_string();
    if record.subject != subject(list) || record.digest != digest(&record.subject, p) {
        return Err(bad(
            "The approval's change is not the one approved; nothing changes.",
        ));
    }
    match record.state {
        State::Approved => {}
        State::Used if record.caller_id == caller.user.id => {
            return Ok(
                json!({ "applied": true, "list": list.as_str(), "sha256": short(&sha), "note": "Already applied." }),
            );
        }
        State::Pending => {
            return Err(bad(format!(
                "Approval {id} waits for the owner's passkey on the console's Approvals tab."
            )));
        }
        _ => {
            return Err(bad(format!(
                "Approval {id} cannot run: it is {}.",
                record.state.name()
            )));
        }
    }
    let mut entries: Vec<String> = crate::privacy::list(cx.env, list)
        .await?
        .iter()
        .map(|e| core::normalize(e))
        .collect();
    let term = if remove {
        None
    } else {
        let kept = directory(cx.env, "setting.get", json!({ "key": pending_key(&sha) })).await?;
        let term = kept
            .as_str()
            .map(core::normalize)
            .filter(|t| core::term_digest(t) == sha)
            .ok_or_else(|| {
                bad("The proposed term is no longer kept (it waited too long): propose it again.")
            })?;
        let sources = crate::privacy::sources(cx.env).await?;
        if let Some(why) = core::add_refusal(list, &term, &sources) {
            return Err(bad(format!("Refused now: {why}.")));
        }
        Some(term)
    };
    let taken = directory(
        cx.env,
        "approval.take",
        json!({ "id": id, "digest": record.digest, "caller_id": caller.user.id }),
    )
    .await?;
    if let Some(why) = taken["refused"].as_str() {
        return Err(bad(format!("The change does not run: {why}.")));
    }
    match term {
        Some(t) => {
            if !entries.contains(&t) {
                entries.push(t);
            }
        }
        None => entries.retain(|e| core::term_digest(e) != sha),
    }
    entries.sort();
    entries.dedup();
    put_list(cx.env, list, &entries).await?;
    if !remove {
        directory(
            cx.env,
            "setting.put",
            json!({ "key": pending_key(&sha), "value": "", "ttl_ms": 1 }),
        )
        .await?;
    }
    worker::console_log!(
        "{}",
        json!({ "audit": LIST_KIND, "approval": id, "list": list.as_str(),
                "action": p["action"], "sha256": short(&sha) })
    );
    Ok(json!({
        "applied": true,
        "list": list.as_str(),
        "action": p["action"],
        "sha256": short(&sha),
        "entries": entries.len(),
    }))
}

/// Why approval `r` may not change a list for owner `person_id`: it must name them as its
/// approver and have been decided with their own passkey, never under a grant. Pure.
pub fn approver_refusal(r: &Record, person_id: &str) -> Option<String> {
    (r.approver_id.as_deref() != Some(person_id) || r.delegated_by_grant.is_some()).then(|| {
        "This privacy list change was not approved by you with your passkey; nothing changes."
            .into()
    })
}

/// The answer of `privacy_lists_status`: counts, and the exempt entries' SHA-256 prefixes when
/// asked. Never a term. Pure.
pub fn status_answer(
    exempt: &[String],
    terms: &[String],
    deny_terms: usize,
    vocabulary: usize,
    hashes: bool,
) -> Value {
    let mut out = json!({
        "exempt": { "entries": exempt.len() },
        "terms": { "entries": terms.len() },
        "deny_terms": deny_terms,
        "vocabulary": vocabulary,
    });
    if hashes {
        let mut h: Vec<String> = exempt
            .iter()
            .map(|e| short(&core::term_digest(e)).to_string())
            .collect();
        h.sort();
        out["exempt"]["sha256"] = json!(h);
    }
    out
}

/// `privacy_lists_status`.
pub async fn status(cx: &Context<'_>, args: &Value) -> Result<Value> {
    if cx.caller.is_none() {
        return Err(bad("privacy_lists_status needs a caller"));
    }
    let exempt = crate::privacy::list(cx.env, List::Exempt).await?;
    let terms = crate::privacy::list(cx.env, List::Terms).await?;
    let rules = crate::privacy::rules(cx.env).await?;
    Ok(status_answer(
        &exempt,
        &terms,
        rules.len(),
        crate::privacy::vocabulary().len(),
        args["hashes"].as_bool().unwrap_or(false),
    ))
}
