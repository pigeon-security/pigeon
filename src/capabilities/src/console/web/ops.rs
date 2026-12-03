//! The app's one read path, `/app/op`: the browser-facing tool subset. Do not accept tool
//! schemas as an allowlist: some tools that list data also change settings when given optional
//! arguments (`ai_agents_config`, `ai_agents_models`), or clean up as they read
//! (`data_ingest_status`), so each read lists the arguments it may take. Every op runs through
//! `dispatch` as the signed-in person (or, for the iOS app by bearer, the person its token acts
//! for, run exactly as that person: [`super::app_person`]), under the same scope and policy as
//! MCP; the `app_*` ops are the console's own reads. Nothing here writes: every write, a run's stop, note and
//! extension included, goes through the console's write path (`console::write`).

use serde_json::{Value, json};
use worker::{Response, Result};

use super::{READ_MS, answer, bad, failed, timed};
use crate::membership::{self, Role};
use crate::site_passkeys::console as site_access;
use crate::users::{Caller, User, directory};
use crate::{Context, approvals, dispatch, dispatch_checked};

/// The reads the console may make, each with the only arguments it may be given. The called
/// tools still check their own types and ranges.
pub const READS: &[(&str, &[&str])] = &[
    ("shared_sites_status", &["instance"]),
    (crate::instances::tenancy::zone::TOOL, &["instance", "zone"]),
    // The timeline (docs/plans/console-timeline.md): one space's, or every space's.
    (
        crate::timeline::LIST,
        &[
            "instance", "from_ms", "to_ms", "groups", "q", "cursor", "limit",
        ],
    ),
    (crate::timeline::SUMMARY, &["instance", "range"]),
    // The settings sheet: an area's Enable or Disable and email forwarding, each planned as one
    // record change; the space's site footer.
    (
        crate::console::areas::AREA_PLAN,
        &["instance", "area", "on"],
    ),
    (
        crate::console::areas::EMAIL_FORWARD_PLAN,
        &["instance", "changes"],
    ),
    (crate::console::areas::SITE_FOOTER, &["instance"]),
    (crate::instances::tenancy::conversion::TOOL, &["instance"]),
    (
        crate::instances::tenancy::conversion::REVIEW_TOOL,
        &["instance"],
    ),
    // What waits (P5), filtered by instance, and landings: the timeline's Needs you draws each
    // pending approval's change from `app_inbox`. The views that read the rest here (Inbox,
    // Sessions › Live, Cost, CI › Jobs, Jobs › Runs) were retired by the timeline
    // (docs/plans/console-timeline.md, phase 8), but every tool read stays listed: this list is
    // also what a viewer may read (`membership::tool_need`), and the timeline reads them as the
    // person.
    ("app_inbox", &["instance"]),
    ("approvals_list", &[]),
    // Approval cards (docs/plans/console-approvals-home.md): the open ones, and those ended in
    // the last day, that the person may see; of one space when given.
    (APP_CARDS, &["space"]),
    ("land_list", &["limit", "state", "since"]),
    ("ai_agents_inbox", &["since", "brief", "report", "fields"]),
    // Instances: the list, a record's overview, its link, its capabilities.
    ("instances_list", &[]),
    ("console_manifest", &["instance"]),
    ("app_linked_details", &["instance"]),
    ("app_jobs_audit_plan", &["instance"]),
    ("app_federation_people", &["instance"]),
    (crate::digitalocean::STATUS, &["instance"]),
    (crate::digitalocean::VERIFY, &["instance"]),
    (crate::digitalocean::spaces::STATUS, &["instance"]),
    (crate::digitalocean::spaces::VERIFY, &["instance"]),
    (crate::digitalocean::health::STATUS, &["instance"]),
    (crate::digitalocean::health::JOBS, &["instance"]),
    (crate::digitalocean::health::JOB, &["instance", "id"]),
    ("capabilities_versions", &["instance", "changelog"]),
    ("capabilities_upgrade_plan", &["instance"]),
    // Capability options (docs/plans/capability-options.md): one capability's drawer, and every
    // capability's row.
    (
        crate::console::options_read::DRAWER,
        &["instance", "capability"],
    ),
    (crate::console::options_read::LIST, &["instance"]),
    // Site: releases (immutable, and the live pointer) and visitors.
    ("site_releases", &["instance", "limit"]),
    ("app_site_hosts", &["instance"]),
    (
        "app_site_visitors",
        &["instance", "site", "host", "segment"],
    ),
    // Storage, source, CI, metrics and ingest, scoped by their own arguments. With `instance`,
    // an op in `INSTANCE_OPS` is bound to that instance's approved record first.
    ("data_read_accounts", &[]),
    ("data_read_list_buckets", &["account"]),
    (
        "data_read_list_objects",
        &[
            "account",
            "bucket",
            "delimiter",
            "instance",
            "max_keys",
            "prefix",
            "source",
            "token",
        ],
    ),
    // Only with `instance`: the instance's approved location or data store (attachments of
    // Email › Mailboxes download through it).
    ("data_read_get_object", &["instance", "key", "source"]),
    ("data_read_head_object", &["account", "bucket", "key"]),
    ("source_resolve_revision", &["instance", "revision"]),
    ("source_read_file", &["instance", "path", "revision"]),
    ("source_tokens", &[]),
    (
        "ci_jobs",
        &[
            "caller", "commit", "instance", "limit", "repo", "state", "task",
        ],
    ),
    ("ci_status", &["id", "instance"]),
    ("ci_pool", &[]),
    ("observability_summary", &["hours"]),
    ("observability_errors", &["hours", "limit", "worker"]),
    ("observability_worker_metrics", &["instance", "hours"]),
    ("data_ingest_report", &["instance", "run"]),
    ("data_ingest_connections", &["instance"]),
    ("app_mail_backfill_accounts", &["instance"]),
    ("data_ingest_connection_verify", &["instance", "connection"]),
    // Data's large-file key: its state and verify (capability options, phase 5).
    ("data_ingest_multipart_check", &["instance"]),
    // Every job of the instance, and one job (docs/plans/jobs-unified.md): the timeline's Data
    // group and the data-ingest drawer's "Last ingest run" check.
    (
        crate::jobs::LIST,
        &["instance", "kind", "provider", "state", "since"],
    ),
    (crate::jobs::GET, &["instance", "id"]),
    // Email (docs/plans/email.md): the instance's mailboxes and messages, read from its data
    // Worker. The writes (`data_email_address_set`, `data_email_forward_set`) are never reads.
    ("data_email_status", &["instance"]),
    ("data_email_mailboxes", &["instance"]),
    (
        "data_email_list",
        &[
            "instance", "mailbox", "since", "from", "cursor", "limit", "source",
        ],
    ),
    ("data_email_get", &["instance", "id"]),
    ("data_email_reparse_status", &["instance", "run"]),
    // Sessions › Compare; runs and cost, which the timeline reads.
    (
        "ai_agents_status",
        &["run", "limit", "live", "turns", "brief", "report", "fields"],
    ),
    ("ai_agents_compare", &["days", "role"]),
    ("cost_daily", &["range"]),
    // Access: secrets (names and state only), tokens, people, passkeys, apps.
    ("secrets_list", &["instance"]),
    ("credentials_expiry", &[]),
    ("app_proxy_tokens", &[]),
    ("app_people", &[]),
    ("tokens_status", &[]),
    ("users_people", &[]),
    ("users_list", &[]),
    ("passkeys_list", &["user_id"]),
    ("oauth_clients", &[]),
    ("users_whoami", &[]),
    // Platform: architecture (of the selected instance), models (read with no `set`), limits
    // (read with no arguments).
    ("architecture_describe", &["public", "svg", "instance"]),
    // The map itself, drawn for the selected instance in each theme and width.
    ("architecture_draw", &["instance", "mode", "width", "theme"]),
    ("ai_agents_models", &[]),
    ("ai_agents_config", &[]),
    // Whether every landing waits for approval: the `land` drawer's value (capability options,
    // phase 7). Its write is `land-approval`.
    (LAND_APPROVAL, &[]),
];

/// The console's read of approval cards: `[cards::View]`.
pub const APP_CARDS: &str = "app_cards";

/// The console's read of the landing-approval setting.
pub const LAND_APPROVAL: &str = "app_land_approval";

/// The reads that are an instance tool's registration (`instances::tools`). Called with an
/// `instance`, each is bound to that instance's approved record as the instance MCP endpoint
/// binds it ([`bind_global`](crate::instances::tools::bind_global)): refused when the record
/// does not enable it or an argument falls outside its registration, such as a raw storage
/// `account` or a CI `repo`.
pub const INSTANCE_OPS: &[&str] = &[
    "data_read_list_objects",
    "data_read_get_object",
    "data_email_status",
    "data_email_mailboxes",
    "data_email_list",
    "data_email_get",
    "data_email_reparse_status",
    "source_resolve_revision",
    "source_read_file",
    "ci_jobs",
    "ci_status",
    "observability_worker_metrics",
    "data_ingest_report",
    "data_ingest_connections",
    "data_ingest_connection_verify",
    crate::jobs::LIST,
    crate::jobs::GET,
];

/// The arguments read `name` may take, when it is one.
pub fn read_keys(name: &str) -> Option<&'static [&'static str]> {
    READS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, keys)| *keys)
}

/// The pending items of an `approvals_list` answer that concern `instance`; landings only when
/// `home` (the instance the platform runs in), since only it lands. The delegations waiting for
/// the person's passkey (`grants`) and those in force (`delegations`) are filtered the same way
/// (docs/plans/approval-delegation.md); an answer without them stays without them.
pub fn inbox_for(mut listing: Value, instance: &str, home: bool) -> Value {
    // A new space's first record waits on the home space, as the timeline pins it there.
    let new_space = |v: &Value| home && crate::timeline::new_space(v);
    let of = |v: &Value| {
        [
            &v["args"]["instance"],
            &v["instance"],
            &v["summary"]["instance"],
            &v["summary"]["args"]["instance"],
        ]
        .into_iter()
        .any(|i| i.as_str() == Some(instance))
    };
    if let Some(items) = listing["drafts"].as_array_mut() {
        items.retain(|v| of(v) || new_space(v));
    }
    for list in [
        "calls",
        "plans",
        "other",
        "recent",
        "cards",
        "grants",
        "delegations",
    ] {
        if let Some(items) = listing[list].as_array_mut() {
            items.retain(of);
        }
    }
    if !home && let Some(items) = listing["landings"].as_array_mut() {
        items.clear();
    }
    listing
}

/// For one of the console's own `app_*` reads, the instance it is about (`None`: the home
/// instance), whose viewer role it needs; `None` for a tool read, which `dispatch_checked`
/// checks, and for the whole inbox, which lists only what the person may decide.
pub fn app_read_instance<'a>(name: &str, args: &'a Value) -> Option<Option<&'a str>> {
    let instance = args["instance"].as_str().filter(|id| !id.is_empty());
    match name {
        "app_inbox" if instance.is_none() => None,
        // Each card is read by its own space's role.
        APP_CARDS => None,
        n if n.starts_with("app_") => Some(instance),
        _ => None,
    }
}

/// The op allowlist: whether `/app/op` runs `name` with `args`.
pub fn allowed(name: &str, args: &Value) -> bool {
    let Some(object) = args.as_object() else {
        return false;
    };
    if object.get(approvals::ARG).is_some_and(|v| {
        !v.as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 128)
    }) {
        return false;
    }
    let only = |keys: &[&str]| {
        object
            .keys()
            .all(|key| key == approvals::ARG || keys.contains(&key.as_str()))
    };
    read_keys(name).is_some_and(only)
}

// Read only this instance. Never fall back to a person's other link or the platform's stores.
async fn linked_details(cx: &Context<'_>, args: &Value) -> Result<Value> {
    use crate::instances::record::{AccountRef, worker_for};
    let id = args["instance"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad("expected a linked instance ID"))?;
    let Some(record) = crate::instances::one(cx.env, id).await? else {
        return Err(bad("no such linked instance"));
    };
    let AccountRef::Linked { account_id } = &record.account else {
        return Err(bad("expected a linked instance"));
    };
    let link = crate::linked::link(cx.env, id).await?;
    let status = match link.as_ref() {
        Some(link)
            if link.instance != id
                || account_id.as_ref().is_some_and(|id| id != &link.account_id) =>
        {
            json!({ "status": "account mismatch" })
        }
        Some(link) => json!({
            "status": if link.failed.is_some() { "refresh failed" } else { "linked" },
            "account_name": link.account_name,
            "account_id": link.account_id,
            "linked_ms": link.linked_ms,
            "scope": link.scope,
            "access_expires_ms": link.expires_at_ms,
            "fresh": link.expires_at_ms > worker::js_sys::Date::now(),
        }),
        None => json!({ "status": "not linked" }),
    };
    let incumbent = if let Some(account) = account_id {
        crate::instances::tenancy::group(cx.env, account)
            .await?
            .and_then(|group| group.entry(id).cloned())
            .map(|owner| {
                json!({
                    "pending": owner.record_version != record.version || owner.review.is_none()
                })
            })
    } else {
        None
    };
    Ok(json!({
        "id": id,
        "link": status,
        "incumbent": incumbent,
        "worker": record.worker.clone().or_else(|| worker_for(&record).ok().flatten()),
    }))
}

/// `args` bound to the approved record of the instance they name, for an op in
/// [`INSTANCE_OPS`]; any other call's arguments unchanged.
async fn bound(cx: &Context<'_>, name: &str, args: &Value) -> Result<Value> {
    let Some(id) = args
        .get("instance")
        .filter(|_| INSTANCE_OPS.contains(&name))
    else {
        return Ok(args.clone());
    };
    let id = id
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad("`instance` must be an instance id"))?;
    let record = crate::instances::one(cx.env, id).await?;
    crate::instances::tools::bind_global(id, record.as_ref(), name, args).map_err(|why| bad(&why))
}

/// Access › Tokens: the live proxy credentials and those that ended in the last two weeks, by
/// id, label, who issued each and when each ends. Never a value or a hash.
async fn proxy_tokens(cx: &Context<'_>) -> Result<Value> {
    let tokens = directory(
        cx.env,
        "proxy.tokens",
        json!({ "expired_within_ms": crate::expiry::EXPIRED_SHOWN_MS }),
    )
    .await?;
    Ok(json!({ "tokens": tokens }))
}

/// Access › People: each person with their passkeys (no key material) and whether they are an
/// admin; `app_groups`, the apps acting for people rolled up one per real app and person
/// (`crate::delegates`), with their clients as `members`, those acting for no one under a null
/// `person`; `apps`, the same one per service user, with the person it acts for, its live token
/// count, its kind and the `app` it rolls up into (the iOS app reads these); and who is asking
/// and whether they are an admin.
async fn people(cx: &Context<'_>, me: &str) -> Result<Value> {
    let all = directory(cx.env, "people.list", json!({})).await?;
    let clients = directory(cx.env, "oauth.clients", json!({})).await?;
    let list = |v: &Value, k: &str| v[k].as_array().cloned().unwrap_or_default();
    let oauth: Vec<&str> = clients
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["service_user_id"].as_str())
        .collect();
    let passkeys = list(&all, "passkeys");
    let people: Vec<Value> = list(&all, "people")
        .iter()
        .map(|p| {
            let name = p["name"].as_str().unwrap_or_default();
            json!({
                "id": p["id"],
                "name": name,
                "initials": crate::users::initials(name),
                "created_at": p["created_at"],
                "admin": p["role"] == crate::users::ADMIN,
                "passkeys": passkeys.iter().filter(|k| k["user_id"] == p["id"]).collect::<Vec<_>>(),
            })
        })
        .collect();
    let grants: Vec<crate::delegates::Grant> = list(&all, "grants")
        .iter()
        .map(crate::delegates::Grant::from_row)
        .collect();
    let app_groups = crate::delegates::group(&grants);
    let apps: Vec<Value> = list(&all, "apps")
        .into_iter()
        .map(|mut a| {
            let app = a["id"].as_str().is_some_and(|id| oauth.contains(&id));
            a["kind"] = json!(if app { "app" } else { "service" });
            let id = a["id"].as_str().unwrap_or_default();
            if let Some(g) = crate::delegates::app_with(&app_groups, id) {
                a["app"] = g["app"].clone();
                a["app_label"] = g["label"].clone();
            }
            a
        })
        .collect();
    // Whether the one asking is an admin, so the view offers only what they may do; every
    // write checks again.
    let me_admin = people.iter().any(|p| p["id"] == me && p["admin"] == true);
    // Per-instance roles (docs/plans/membership.md), on the instances the one asking may see;
    // `manage` lists those where they may change them (an admin's: all; an owner's: theirs).
    let access = membership::access(cx.env, me).await?;
    let members = directory(cx.env, "members.all", json!({})).await?;
    let (instances, people) = with_roles(&access, people, members.as_array().map_or(&[], |v| v));
    let manage: Vec<&String> = instances
        .iter()
        .filter(|i| access.may_manage(i).is_ok())
        .collect();
    Ok(json!({
        "me": me, "me_admin": me_admin, "people": people, "apps": apps,
        "app_groups": app_groups, "instances": instances, "manage": manage,
    }))
}

/// The instances `access` may see, and `people` each with `roles`: their role on each of those
/// instances, from the `members` rows (`instance`, `person_id`, `role`); an admin is `owner`
/// everywhere.
pub fn with_roles(
    access: &membership::Access,
    mut people: Vec<Value>,
    members: &[Value],
) -> (Vec<String>, Vec<Value>) {
    let instances: Vec<String> = access
        .visible(access.instances.iter().map(String::as_str))
        .into_iter()
        .map(str::to_string)
        .collect();
    for p in &mut people {
        let admin = p["admin"] == true;
        let roles: serde_json::Map<String, Value> = instances
            .iter()
            .filter_map(|i| {
                let role = if admin {
                    Some(Role::Owner.name())
                } else {
                    members
                        .iter()
                        .find(|m| m["instance"] == i.as_str() && m["person_id"] == p["id"])
                        .and_then(|m| m["role"].as_str())
                };
                role.map(|r| (i.clone(), json!(r)))
            })
            .collect();
        p["roles"] = Value::Object(roles);
    }
    (instances, people)
}

/// The inbox for `args.instance`, or all of it.
async fn inbox(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let listing = dispatch(cx, "approvals_list", &serde_json::json!({})).await?;
    let Some(id) = args["instance"].as_str().filter(|id| !id.is_empty()) else {
        return Ok(listing);
    };
    let home = crate::instances::one(cx.env, id)
        .await?
        .is_some_and(|r| r.account == crate::instances::record::AccountRef::Home);
    Ok(inbox_for(listing, id, home))
}

/// Called after the console's JSON check and its person check: a same-origin request with a
/// standard person's session, or an app's bearer acting for a standard person.
pub(super) async fn serve(
    cx: &Context<'_>,
    host: &str,
    person: User,
    body: &Value,
) -> Result<Response> {
    let Some(name) = body["name"].as_str().filter(|_| {
        body.as_object()
            .is_some_and(|o| o.len() == 2 && o.contains_key("args"))
    }) else {
        return failed(&bad("expected { name, args }"));
    };
    let args = &body["args"];
    if !allowed(name, args) {
        return answer(
            &json!({ "error": "operation or arguments not allowed in the app" }),
            403,
        );
    }
    // An old id during R1's compat window reads as the id it was renamed to.
    let current = match crate::instances::current_args(cx.env, args).await {
        Ok(c) => c,
        Err(e) => return failed(&e),
    };
    let args = current.as_ref().unwrap_or(args);
    let caller = Caller {
        user: person,
        acting_for: None,
        run: None,
    };
    let person_cx = Context {
        account: cx.account,
        env: cx.env,
        hosted: cx.hosted,
        caller: Some(&caller),
        caller_note: None,
        instance: None,
        worker: cx.worker,
    };
    let call = async {
        // The console's own reads need viewer on their instance, or on home for a platform-wide
        // one (docs/plans/membership.md); a tool read is checked by `dispatch_checked`.
        if let Some(instance) = app_read_instance(name, args) {
            membership::require(cx.env, &caller.user, instance, Role::Viewer).await?;
        }
        match name {
            "app_linked_details" => linked_details(&person_cx, args).await,
            "app_federation_people" => {
                let id = args["instance"]
                    .as_str()
                    .ok_or_else(|| bad("expected an instance ID"))?;
                membership::access(cx.env, &caller.user.id)
                    .await?
                    .may_manage(id)
                    .map_err(|why| bad(&why))?;
                let roster = directory(cx.env, "members.list", json!({"instance": id})).await?;
                Ok(roster["members"].clone())
            }
            "app_jobs_audit_plan" => {
                let id = args["instance"]
                    .as_str()
                    .ok_or_else(|| bad("expected an instance ID"))?;
                membership::require(cx.env, &caller.user, Some(id), Role::Operator).await?;
                let record = crate::instances::one(cx.env, id)
                    .await?
                    .ok_or_else(|| bad("instance not found"))?;
                crate::jobs_audit::configuration_plan(cx.env, host, &record).await
            }
            "app_inbox" => inbox(&person_cx, args).await,
            "app_mail_backfill_accounts" => {
                let instance = args["instance"]
                    .as_str()
                    .ok_or_else(|| bad("expected an instance ID"))?;
                crate::mail_backfill::accounts(&person_cx, instance).await
            }
            APP_CARDS => crate::cards::app_cards(cx.env, &caller.user, args).await,
            "app_proxy_tokens" => proxy_tokens(&person_cx).await,
            "app_people" => people(&person_cx, &caller.user.id).await,
            "app_site_hosts" => site_access::site_hosts(host, cx.env, args).await,
            "app_site_visitors" => site_access::visitors(host, cx.env, args).await,
            crate::console::areas::AREA_PLAN => {
                crate::console::areas::area_plan(&person_cx, args).await
            }
            crate::console::areas::EMAIL_FORWARD_PLAN => {
                crate::console::areas::email_forward_plan(&person_cx, args).await
            }
            crate::console::areas::SITE_FOOTER => {
                crate::console::areas::site_footer(&person_cx, args).await
            }
            LAND_APPROVAL => crate::land::approval(cx.env).await,
            crate::digitalocean::STATUS
            | crate::digitalocean::VERIFY
            | crate::digitalocean::spaces::STATUS
            | crate::digitalocean::spaces::VERIFY
            | crate::digitalocean::health::STATUS
            | crate::digitalocean::health::JOBS
            | crate::digitalocean::health::JOB => {
                let id = args["instance"]
                    .as_str()
                    .ok_or_else(|| bad("expected an instance ID"))?;
                let record = crate::instances::one(cx.env, id)
                    .await?
                    .ok_or_else(|| bad("there is no approved instance"))?;
                let scope = crate::instances::tools::Scope::new(&record)?;
                let scoped = Context {
                    instance: Some(&scope),
                    ..person_cx
                };
                dispatch_checked(&scoped, name, args).await
            }
            _ => {
                let args = bound(&person_cx, name, args).await?;
                dispatch_checked(&person_cx, name, &args).await
            }
        }
    };
    match timed(READ_MS, call).await {
        Ok(data) => answer(&json!({ "data": data }), 200),
        Err(e) => failed(&e),
    }
}
