//! Instances: named units of what the platform runs, here or in a Cloudflare account a person
//! linked. Code declares only their shape ([`record`]); every value an instance holds (its
//! account, zones, sites, buckets, Workers, routes, subdomains and repository) is data, kept in
//! the Directory. A record changes only with the signed-in person's passkey, bound to the hash of
//! the exact record they approve and to the version they edited, so pigeon touches only what a
//! person named. The console's Instances tab shows every instance and edits one; over MCP they
//! can only be listed.

pub mod account_move;
pub mod data_apply;
pub mod data_ingest_runtime;
pub mod data_mint;
pub mod data_plan;
pub mod data_publisher;
pub mod home;
pub mod home_site;
pub mod layout;
pub mod manifest;
pub mod plan;
pub(crate) mod publishing;
pub mod record;
pub mod redirects;
pub mod release;
pub mod rename;
mod renaming;
pub mod retire;
mod retiring;
pub mod site_mount;
pub mod sites_migration;
pub mod sites_migration_release;
pub mod tenancy;
pub mod tools;
pub mod zone_move;

use pigeon_core::mcp::Tool;

use serde_json::{Value, json};
use worker::{Env, Error, Method, Result};

use crate::console::sections::Section;
use crate::passkeys::Passkeys;
use crate::users::{Caller, User, directory};
use crate::{Call, Capability, Context, arg, to_value, unknown};
use record::{Instance, Rules};

/// The Worker that serves instances' platform subdomains, by host.
pub const SITES_WORKER: &str = "pigeon-sites";

/// The Directory key holding the list of instance ids.
pub const INDEX: &str = "instances:index";
/// How long a record is kept: for good, in practice (a century).
pub const KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;
/// The largest record accepted, in bytes.
const MAX_RECORD: usize = 32 * 1024;

/// The instances capability.
pub struct Instances {
    /// The platform's own zone, under which subdomain targets are served.
    pub zone: String,
    pub passkeys: Passkeys,
}

/// The Directory key of instance `id`'s record.
pub fn key(id: &str) -> String {
    format!("instance:{id}")
}

/// A record to start from on the console, with every kind of target.
pub fn template() -> Value {
    json!({
        "id": "example",
        "title": "example",
        "account": { "kind": "linked", "account_id": null },
        "zones": ["example.com"],
        "repo": { "kind": "github", "full_name": "owner/repo", "installation": null },
        "worker": "example",
        "sites": [{
            "name": "blog",
            "bucket": "example-site",
            "jurisdiction": "eu",
            "build": "workloads/example.com/blog",
            "targets": [
                { "kind": "preview" },
                { "kind": "zone", "hostname": "example.com", "route": "example.com/*", "enabled": false },
                { "kind": "subdomain", "label": "example" }
            ]
        }],
        "version": 0
    })
}

fn bad(why: &str) -> Error {
    Error::RustError(why.to_string())
}

/// Every instance's record, in id order.
pub async fn all(env: &Env) -> Result<Vec<Instance>> {
    let mut out = Vec::new();
    for id in ids(env).await? {
        if let Some(i) = one(env, &id).await? {
            out.push(i);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Instance `id`'s record, if there is one. An id renamed by a migration that has run (R1)
/// answers the record it was renamed to ([`rename::record`]).
pub async fn one(env: &Env, id: &str) -> Result<Option<Instance>> {
    rename::record(&renaming::Live { env }, id).await
}

/// The id `id` was renamed to, once its rename has run ([`rename::resolve`]): only an
/// [`rename::ALIASES`] id whose tombstone exists, and any other id is answered without a read.
/// Before the migration, `None`.
pub async fn renamed(env: &Env, id: &str) -> Result<Option<String>> {
    rename::resolve(&renaming::Live { env }, id).await
}

/// `args` with its `instance` argument naming the id it was renamed to, when it names a renamed
/// id; `None` when nothing changes ([`rename::current_args`]). What every tool call and console
/// read does with an old id during the compat window.
pub async fn current_args(env: &Env, args: &Value) -> Result<Option<Value>> {
    rename::current_args(&renaming::Live { env }, args).await
}

/// `instances_list`: the instances the person the caller is or acts for may see (an admin: all;
/// docs/plans/membership.md), so the console's and the iOS app's switcher shows only theirs. A
/// caller acting for no one (the platform's own automation) sees all, as before.
async fn listed(cx: &Context<'_>) -> Result<Vec<Instance>> {
    let everyone = all(cx.env).await?;
    let Some(person) = cx.caller.and_then(crate::users::person_of) else {
        return Ok(everyone);
    };
    let access = crate::membership::access(cx.env, &person.id).await?;
    Ok(everyone
        .into_iter()
        .filter(|i| access.role(&i.id).is_some())
        .collect())
}

async fn ids(env: &Env) -> Result<Vec<String>> {
    match directory(env, "setting.get", json!({ "key": INDEX })).await? {
        Value::String(text) => Ok(serde_json::from_str(&text)?),
        _ => Ok(Vec::new()),
    }
}

async fn put(env: &Env, key: &str, value: &str) -> Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": key, "value": value, "ttl_ms": KEPT_MS }),
    )
    .await?;
    Ok(())
}

impl Instances {
    /// The labels a subdomain may not take: the platform's own hostnames under its zone.
    fn reserved(&self, cx: &Context<'_>) -> Vec<String> {
        let hosts: Vec<String> = cx
            .hosted
            .capabilities
            .iter()
            .flat_map(|c| c.footprint().hostnames.into_iter().map(|h| h.host))
            .collect();
        record::reserved_labels(&hosts, &self.zone)
    }

    /// The Worker names an instance may not take: the hosting Worker's and every Worker a
    /// capability declares.
    fn workers(&self, cx: &Context<'_>) -> Vec<String> {
        let mut names = vec![cx.hosted.worker.to_string()];
        for c in cx.hosted.capabilities {
            let f = c.footprint();
            names.extend(f.workers.into_iter().map(|w| w.name));
            names.extend(
                f.hostnames
                    .into_iter()
                    .map(|h| h.worker)
                    .filter(|w| !w.is_empty()),
            );
        }
        names.sort();
        names.dedup();
        names
    }

    /// Parses `text` and checks it against every other instance: the record, or the problems.
    async fn check(
        &self,
        cx: &Context<'_>,
        text: &str,
    ) -> Result<std::result::Result<(Instance, Option<Instance>), Vec<String>>> {
        if text.len() > MAX_RECORD {
            return Ok(Err(vec!["the record is larger than 32 KiB".into()]));
        }
        let record: Instance = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => return Ok(Err(vec![format!("the record is not an instance: {e}")])),
        };
        if let Some(to) = renamed(cx.env, &record.id).await? {
            return Ok(Err(vec![format!(
                "instance {} was renamed to {to}: edit {to}, or wait until the old id is retired",
                record.id
            )]));
        }
        let everyone = all(cx.env).await?;
        let current = everyone.iter().find(|i| i.id == record.id).cloned();
        let others: Vec<Instance> = everyone.into_iter().filter(|i| i.id != record.id).collect();
        let reserved = self.reserved(cx);
        let workers = self.workers(cx);
        let rules = Rules {
            platform_zone: &self.zone,
            reserved_labels: &reserved,
            reserved_workers: &workers,
            platform_worker: cx.hosted.worker,
        };
        let group = match (
            crate::email::tenant_apex(&record),
            tenancy::linked_id(&record),
        ) {
            (Some(_), Some(account)) => tenancy::group(cx.env, account).await?,
            _ => None,
        };
        let mut problems = record::validate_in(&record, &others, &rules, group.as_ref());
        problems.extend(record::account_change(current.as_ref(), &record));
        // A Data store is never renamed in place (`record::store_rename`).
        if crate::data_store::settings(&record).is_some() {
            problems.extend(record::store_rename(
                &record,
                &ledger(cx.env, &record.id).await?,
            ));
        }
        // Dehydrating (docs/plans/data-dehydrate.md): a person freezes and unfreezes; a
        // freeze waits for unfinished work.
        if let Some(why) = crate::data_store::dehydrate_edit_problem(current.as_ref(), &record) {
            problems.push(why);
        } else if problems.is_empty() && crate::data_store::freezes(current.as_ref(), &record) {
            let unfinished = crate::data_dehydrate::unfinished(cx.env, &record).await?;
            problems.extend(crate::data_store::dehydrate_freeze_refusal(&unfinished));
        }
        let carried: Vec<pigeon_core::versions::Component> = cx
            .hosted
            .capabilities
            .iter()
            .flat_map(|c| c.versions())
            .collect();
        problems.extend(pigeon_core::versions::pin_problems(&record.pins, &carried));
        let at = current.as_ref().map_or(0, |c| c.version);
        if record.version != at {
            problems.push(format!(
                "this record was edited from version {}, but the instance is at version {at}: reload and edit again",
                record.version
            ));
        }
        Ok(if problems.is_empty() {
            Ok((record, current))
        } else {
            Err(problems)
        })
    }

    /// The `instance-put` write's check: the problems, or the changes the record makes.
    async fn put_check(
        &self,
        cx: &Context<'_>,
        id: &str,
        text: &str,
        audit: Option<&str>,
        person: &User,
    ) -> Result<Value> {
        let (record, current) = match self.check(cx, text).await? {
            Ok(pair) => pair,
            Err(errors) => return Ok(json!({ "errors": errors })),
        };
        if record.id != id {
            return Ok(json!({ "errors": ["the record's id is not the target"] }));
        }
        federation_owner(cx, current.as_ref(), &record, person).await?;
        let mut changes = to_value(record::diff(current.as_ref(), &record));
        if changes.as_array().is_some_and(Vec::is_empty) {
            return Ok(json!({ "errors": ["nothing changes"] }));
        }
        let setup = match incumbent_audit_setup(cx.env, current.as_ref(), &record, audit).await {
            Ok(setup) => setup,
            Err(e) => return Ok(json!({"errors": [e.to_string()]})),
        };
        if let Some((prior, action)) = setup {
            let plan = crate::jobs_audit::setup_plan(cx.env, &self.passkeys.host, prior).await?;
            if plan["action"].as_str() != Some(action) {
                return Ok(
                    json!({"errors": ["The audit bucket’s availability changed. Return to setup and review again."]}),
                );
            }
            if let Some(lines) = changes.as_array_mut() {
                let verb = if action == "create" {
                    "Create"
                } else {
                    "Reuse"
                };
                lines.insert(
                    0,
                    json!(format!(
                        "{verb} private R2 bucket {} in this instance’s linked account",
                        plan["bucket"].as_str().unwrap_or_default()
                    )),
                );
            }
        }
        Ok(json!({ "changes": changes }))
    }

    /// The `instance-put` write, approved by `person`'s passkey for this record: checks it
    /// again and stores it a version on.
    async fn put_record(
        &self,
        cx: &Context<'_>,
        id: &str,
        text: &str,
        person: &User,
        audit: Option<&str>,
    ) -> Result<Value> {
        let (mut record, current) = match self.check(cx, text).await? {
            Ok(pair) => pair,
            Err(errors) => return Err(bad(&errors.join("; "))),
        };
        if record.id != id {
            return Err(bad("the record's id is not the target"));
        }
        federation_owner(cx, current.as_ref(), &record, person).await?;
        if let Some((prior, action)) =
            incumbent_audit_setup(cx.env, current.as_ref(), &record, audit).await?
        {
            crate::jobs_audit::setup_apply(cx.env, &self.passkeys.host, prior, action).await?;
            record.version += 1;
            let saved = directory(
                cx.env,
                "instance.jobs_audit_save",
                json!({
                    "instance": id, "base": prior, "record": serde_json::to_string(&record)?
                }),
            )
            .await
            .ok()
            .and_then(|result| result.as_bool())
            .unwrap_or(false);
            if !saved {
                return Err(bad(
                    "The audit bucket was verified, but the Jobs record could not be saved. Reload the instance and review reusing the bucket.",
                ));
            }
            return Ok(
                json!({"message": format!("Jobs audit storage is configured on {} at version {}.", record.id, record.version)}),
            );
        }
        record.version += 1;
        let saved = directory(
            cx.env,
            "instance.record_save",
            json!({
                "instance": id, "base": current, "record": serde_json::to_string(&record)?, "person": person.id
            }),
        )
        .await?;
        if saved != true {
            return Err(bad(
                "the instance changed during the write: reload and review again",
            ));
        }
        let mut index = ids(cx.env).await?;
        if !index.contains(&record.id) {
            index.push(record.id.clone());
            index.sort();
            put(cx.env, INDEX, &serde_json::to_string(&index)?).await?;
            // The person who made a new instance is its first owner.
            crate::membership::grant(
                cx.env,
                &person.id,
                Some(&record.id),
                crate::membership::Role::Owner,
            )
            .await?;
        }
        Ok(json!({
            "message": format!("{} is at version {}, approved by {}.", record.id, record.version, person.name)
        }))
    }

    /// An agent's proposal: checked as an edit on the console is, then kept as an instance
    /// draft for the person the caller acts for to approve. Changes nothing itself.
    async fn propose(&self, cx: &Context<'_>, args: &Value) -> Result<Value> {
        let caller = cx
            .caller
            .ok_or_else(|| bad("proposing an instance needs a known caller"))?;
        let person = caller
            .acting_for
            .as_ref()
            .ok_or_else(|| bad("the caller acts for no person who could approve this"))?;
        let text = serde_json::to_string(&args["record"])?;
        let (record, current) = match self.check(cx, &text).await? {
            Ok(pair) => pair,
            Err(problems) => return Ok(json!({ "problems": problems })),
        };
        if let Err(reason) = incumbent_audit_setup(cx.env, current.as_ref(), &record, None).await {
            return Ok(json!({ "problems": [reason.to_string()] }));
        }
        if crate::federation::changed(current.as_ref(), &record) {
            return Ok(
                json!({"problems": ["An instance owner must set or remove MCP Federation trust in the console."]}),
            );
        }
        let changes = record::diff(current.as_ref(), &record);
        if changes.is_empty() {
            return Ok(json!({ "problems": ["nothing changes"] }));
        }
        let incumbent = if let Some(prior) = current.as_ref() {
            crate::jobs_audit::incumbent_group(cx.env, prior)
                .await?
                .is_some()
        } else {
            false
        };
        let base = current.as_ref().map_or(0, |c| c.version);
        let payload = json!({ "record": record, "base_version": base });
        let kind = pigeon_core::approval::Kind::InstanceDraft;
        let digest = pigeon_core::approval::payload_digest(&kind, &record.id, &payload);
        let made = directory(
            cx.env,
            "approval.create",
            json!({
                "kind": kind.name(),
                "subject": record.id,
                "digest": digest,
                "summary": { "instance": record.id, "version_from": base, "changes": changes, "incumbent_re_review": incumbent },
                "payload": payload,
                "caller_id": caller.user.id,
                "approver_id": person.id,
            }),
        )
        .await?;
        Ok(json!({
            "approval": made["record"]["id"],
            "waits_until_ms": made["record"]["expires_ms"],
            "changes": changes,
            "note": if incumbent {
                "The owner approves the record on Approvals, then opens Cloudflare link → Review incumbent changes. Plan after re-review."
            } else { "Nothing changes until the person approves this on the console's Approvals \
                     tab. Once approved, the record is saved and the platform plans the \
                     instance as you: a plan with something to do waits there for the person's \
                     approval too, and is then applied. approvals_status {id: <this approval>} \
                     follows each step." },
        }))
    }
}

/// Federation changes are membership-sensitive even though other instance edits need only operator.
async fn federation_owner(
    cx: &Context<'_>,
    prior: Option<&Instance>,
    next: &Instance,
    person: &User,
) -> Result<()> {
    if !crate::federation::changed(prior, next) {
        return Ok(());
    }
    let Some(prior) = prior else {
        return Err(bad("create the instance before enabling MCP Federation"));
    };
    if record::jobs_audit_change(Some(prior), next) {
        return Err(bad(
            "review Jobs audit setup and MCP Federation trust as separate changes",
        ));
    }
    crate::membership::access(cx.env, &person.id)
        .await?
        .may_manage(&next.id)
        .map_err(|_| bad("only an instance owner can set or remove MCP Federation trust"))?;
    for grant in crate::federation::grants(next)
        .iter()
        .filter(|grant| !crate::federation::grants(prior).contains(grant))
    {
        let peer = one(cx.env, &grant.peer).await?;
        if !peer.is_some_and(|peer| {
            peer.id == grant.peer
                && crate::catalogue::is_home(&peer) != crate::catalogue::is_home(next)
        }) {
            return Err(bad(
                "select the current ID of the home instance or a linked peer",
            ));
        }
        if grant.all_apps {
            let selected: Option<Caller> = serde_json::from_value(
                directory(cx.env, "caller.of", json!({"user_id": grant.person})).await?,
            )?;
            if !selected.is_some_and(|caller| caller.user.kind == "standard") {
                return Err(bad("select a current person for MCP Federation"));
            }
            continue;
        }
        let linked: Option<Caller> = serde_json::from_value(
            directory(cx.env, "caller.of", json!({"user_id": grant.app})).await?,
        )?;
        if !linked.is_some_and(|caller| {
            caller.user.kind == "service"
                && caller
                    .acting_for
                    .is_some_and(|person| person.kind == "standard" && person.id == grant.person)
        }) {
            return Err(bad(
                "the selected app is not currently connected to the named person",
            ));
        }
    }
    Ok(())
}

/// An incumbent record declares its Jobs destination. Provisioning happens in a later
/// approved instance plan, after ownership has been reviewed.
async fn incumbent_audit_setup<'a>(
    env: &Env,
    current: Option<&'a Instance>,
    next: &Instance,
    action: Option<&'a str>,
) -> Result<Option<(&'a Instance, &'a str)>> {
    if let Some(prior) = current
        && let Some(group) = crate::jobs_audit::incumbent_group(env, prior).await?
    {
        if action.is_some() {
            return Err(bad(
                "Approve the incumbent record and re-review before setting up its Jobs audit bucket.",
            ));
        }
        group
            .incumbent_jobs_edit(prior, next)
            .map_err(tenancy::bad)?;
        return Ok(None);
    }
    audit_setup_change(current, next, action)
}

/// Bind setup to the existing linked account, the deterministic/configured bucket, and the
/// reviewed action. Drafts and ordinary JSON edits cannot create or bypass audit setup.
fn audit_setup_change<'a>(
    current: Option<&'a Instance>,
    next: &Instance,
    action: Option<&'a str>,
) -> Result<Option<(&'a Instance, &'a str)>> {
    if !record::jobs_audit_change(current, next) {
        return if action.is_none() {
            Ok(None)
        } else {
            Err(bad("There is no Jobs audit setup change in this record."))
        };
    }
    let (Some(prior), Some(action)) = (current, action) else {
        return Err(bad(
            "Set up the required Jobs audit bucket from the instance’s Capabilities console.",
        ));
    };
    if next.account != prior.account {
        return Err(bad(
            "Link the target Cloudflare account first, then review Jobs audit setup.",
        ));
    }
    let suggested = crate::jobs_audit::record_default_bucket(prior);
    let expected = crate::jobs_audit::configured_bucket(prior).unwrap_or(&suggested);
    if crate::jobs_audit::configured_bucket(next) != Some(expected)
        || next.sites.iter().any(|site| site.bucket == expected)
    {
        return Err(bad(
            "Jobs requires the reviewed private audit bucket, separate from any site bucket.",
        ));
    }
    Ok(Some((prior, action)))
}

/// `multi-instance` (docs/plans/capability-scoping.md, M2): what the platform does across its
/// instances, split out of [`Instances`]: Instances › All instances, Platform › Endpoints, and
/// creating instances (`instance_propose` of a record with a new id) and linking them
/// (`/linked/begin`). Home-only (`catalogue::MULTI_INSTANCE`): a record that is not home may
/// not enable it, and the manifest never shows its views elsewhere. Its tools stay served by
/// `instances` and `linked`, on the platform Worker, which only home's console reaches.
pub struct MultiInstance;

impl Capability for MultiInstance {
    fn name(&self) -> &'static str {
        crate::catalogue::MULTI_INSTANCE
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        use pigeon_core::versions::{Component, Kind};
        vec![Component::began(
            crate::catalogue::MULTI_INSTANCE,
            Kind::Capability,
        )]
    }

    fn tools(&self) -> Vec<Tool> {
        Vec::new()
    }

    fn call<'a>(&'a self, _cx: &'a Context<'a>, tool: &'a str, _args: &'a Value) -> Call<'a> {
        Box::pin(async move { Err(unknown(tool)) })
    }

    fn sections(&self) -> Vec<Section> {
        multi_instance_sections()
    }
}

/// The views `multi-instance` adds on the home instance: Instances › All instances and
/// Platform › Endpoints.
pub fn multi_instance_sections() -> Vec<Section> {
    vec![
        Section {
            area: "instances",
            id: "list",
            title: "All instances",
            description: "Every instance, with its account, link and what waits for it.",
            order: 10,
        },
        Section {
            area: "platform",
            id: "endpoints",
            title: "Endpoints",
            description: "The platform's MCP endpoint and each instance's scoped one.",
            order: 30,
        },
    ]
}

/// `instance_subdomains`: each Subdomain target whose plan was applied, with its upstream.
async fn subdomains(env: &Env, zone: &str) -> Result<Value> {
    let mut out = Vec::new();
    for i in all(env).await? {
        for (site, t) in i
            .sites
            .iter()
            .flat_map(|s| s.targets.iter().map(move |t| (s, t)))
        {
            let record::Target::Subdomain { label } = t else {
                continue;
            };
            let host = format!("{label}.{zone}");
            let key = plan::subdomain_key(&host);
            if let Value::String(upstream) =
                directory(env, "setting.get", json!({ "key": key })).await?
            {
                let mut entry = json!({ "host": host, "instance": i.id, "site": site.name, "upstream": upstream });
                if let Some(auth) = &site.auth {
                    entry["auth"] = json!(auth);
                    entry["bucket"] = json!(site.bucket);
                    entry["allow"] = json!(site.allow);
                }
                out.push(entry);
            }
        }
    }
    Ok(Value::Array(out))
}

/// What an instance's account holds now, for [`plan::plan`]. Reads only.
async fn observe(
    account: &pigeon_core::Account,
    instance: &Instance,
    reviewed_incumbent: bool,
) -> Result<(plan::Observed, Vec<(String, Option<String>)>)> {
    use pigeon_core::cloudflare::call;
    use pigeon_core::{r2, workers};
    let site = instance
        .sites
        .iter()
        .find(|site| site.path_mount().is_none());
    let bucket_exists = match site {
        Some(s) => {
            r2::bucket_exists(
                account,
                &r2::Bucket {
                    name: s.bucket.clone(),
                    jurisdiction: s.jurisdiction.clone(),
                },
            )
            .await?
        }
        None => false,
    };
    if instance.shared_sites
        && bucket_exists
        && let Some(site) = site
    {
        r2::require_private_bucket(
            account,
            &r2::Bucket {
                name: site.bucket.clone(),
                jurisdiction: site.jurisdiction.clone(),
            },
        )
        .await?;
    }
    let mut mount_buckets = Vec::new();
    for mount in site_mount::configured(instance) {
        let bucket = r2::Bucket {
            name: mount.bucket,
            jurisdiction: mount.jurisdiction,
        };
        if r2::bucket_exists(account, &bucket).await? {
            r2::require_private_bucket(account, &bucket).await?;
            mount_buckets.push(bucket.name);
        }
    }
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("the instance's account is not a linked one"))?;
    let (worker_exists, workers_dev) = match instance.worker.as_deref() {
        Some(w) if workers::exists(account, w).await? => {
            let path = format!("/accounts/{}/workers/scripts/{w}/subdomain", account.id);
            let sub = call(token, Method::Get, &path, None).await?;
            (true, Some(sub["enabled"].as_bool() == Some(true)))
        }
        _ => (false, None),
    };
    let path = format!("/accounts/{}/workers/subdomain", account.id);
    let account_subdomain = match call(token, Method::Get, &path, None).await {
        Ok(v) => v["subdomain"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Err(e) if workers::is_not_found(&e.to_string()) || e.to_string().contains(": 404:") => None,
        Err(e) => return Err(e),
    };
    let mut domains = Vec::new();
    let mut domain_ids = Vec::new();
    // Each Domain target, then each redirect host: both are custom domains of the Worker.
    let targets = site
        .map(|s| s.targets.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|t| match t {
            record::Target::Domain { hostname } => Some(hostname.clone()),
            _ => None,
        });
    let redirect_hosts = instance
        .redirects
        .iter()
        .map(|r| r.host.to_ascii_lowercase());
    let mount_hosts = instance
        .sites
        .iter()
        .filter_map(|site| site.path_mount().map(|(host, _)| host.to_owned()));
    for hostname in targets.chain(redirect_hosts).chain(mount_hosts) {
        let hostname = &hostname;
        if domains
            .iter()
            .any(|d: &plan::SeenDomain| &d.hostname == hostname)
        {
            continue;
        }
        let zone = instance
            .zones
            .iter()
            .filter(|z| hostname == *z || hostname.ends_with(&format!(".{z}")))
            .max_by_key(|z| z.len());
        let zone_id = match zone {
            Some(z) => {
                let path = format!("/zones?account.id={}&name={z}", account.id);
                let found = call(token, Method::Get, &path, None).await?;
                found
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|z| z["id"].as_str())
                    .map(str::to_string)
            }
            None => None,
        };
        let attached = workers::custom_domains(account, hostname).await?;
        let selected = attached
            .iter()
            .find(|d| d["hostname"].as_str() == Some(hostname));
        let service = selected
            .and_then(|d| d["service"].as_str())
            .map(str::to_string);
        let zone_id = zone_id.filter(|zone| {
            !reviewed_incumbent
                || selected.is_none_or(|domain| {
                    attached.len() == 1
                        && domain["zone_id"].as_str() == Some(zone)
                        && domain["environment"] == "production"
                })
        });
        if let Some(domain) = selected {
            domain_ids.push((hostname.clone(), domain["id"].as_str().map(str::to_string)));
        }
        domains.push(plan::SeenDomain {
            hostname: hostname.clone(),
            zone_id,
            service,
        });
    }
    Ok((
        plan::Observed {
            account_id: account.id.clone(),
            bucket_exists,
            mount_buckets,
            applied_mounts: Vec::new(),
            worker_exists,
            workers_dev,
            account_subdomain,
            domains,
            subdomains: Vec::new(),
        },
        domain_ids,
    ))
}

/// What a linked account holds for the catalogue capabilities `instance`'s record enables, for
/// [`plan::capability_steps`]; reads only, and only for the capabilities it enables. A link
/// without a capability's scope is refused for it, never read with.
async fn observe_capabilities(
    env: &Env,
    account: &pigeon_core::Account,
    instance: &Instance,
) -> Result<plan::SeenCapabilities> {
    let mut seen = plan::SeenCapabilities::default();
    for name in plan::own_workers(instance) {
        if pigeon_core::workers::exists(account, &name).await? {
            seen.workers.push(name);
        }
    }
    let granted = crate::linked::link(env, &instance.id)
        .await?
        .and_then(|l| l.scope);
    if crate::catalogue::hosted_enabled(instance, "secrets") {
        let id = instance.id.as_str();
        match crate::linked::capability_refusal(id, "secrets", granted.as_deref()) {
            Some(why) => seen.refused.push(("secrets".into(), why)),
            None => match crate::secrets::linked_store(account).await {
                Ok(store) => seen.secrets_store = Some(store.is_some()),
                Err(e) => seen.refused.push((
                    "secrets".into(),
                    crate::linked::explain(id, "secrets", &e.to_string()),
                )),
            },
        }
    }
    Ok(seen)
}

/// What the platform's own account holds for the home instance, read with the home token
/// (`account`'s bearer) alone: whether its landing bucket exists. Its Worker is the platform's
/// when it names it (deployed by the Lander, not read: the token holds no Workers-scripts
/// permission), and nothing else is read; [`plan::plan`] keeps or blocks the rest.
async fn observe_home(
    account: &pigeon_core::Account,
    instance: &Instance,
    zone: &str,
    platform_worker: bool,
) -> Result<plan::Observed> {
    use pigeon_core::r2;
    let bucket_exists = match instance.sites.first() {
        Some(s) => {
            r2::bucket_exists(
                account,
                &r2::Bucket {
                    name: s.bucket.clone(),
                    jurisdiction: s.jurisdiction.clone(),
                },
            )
            .await?
        }
        None => false,
    };
    let subdomains = instance
        .sites
        .iter()
        .flat_map(|s| s.targets.iter())
        .filter_map(|t| match t {
            record::Target::Subdomain { label } => Some(plan::SeenSubdomain {
                hostname: record::subdomain_host(label, zone),
                zone_id: None,
                worker: SITES_WORKER.to_string(),
                service: None,
                upstream: None,
            }),
            _ => None,
        })
        .collect();
    Ok(plan::Observed {
        account_id: account.id.clone(),
        bucket_exists,
        mount_buckets: Vec::new(),
        applied_mounts: Vec::new(),
        worker_exists: platform_worker,
        workers_dev: None,
        account_subdomain: None,
        domains: Vec::new(),
        subdomains,
    })
}

pub(crate) async fn ledger(env: &Env, id: &str) -> Result<plan::Ledger> {
    match directory(env, "setting.get", json!({ "key": plan::ledger_key(id) })).await? {
        Value::String(text) => Ok(serde_json::from_str(&text)?),
        _ => Ok(plan::Ledger::default()),
    }
}

/// A rescan plan must carry its kickoff, or stop with why: a plan that asked for a rescan and
/// silently left it out (a capability awaiting a re-link, say) is refused instead.
fn rescan_planned(steps: &[plan::Step]) -> Result<()> {
    if steps.iter().any(plan::Step::stops)
        || steps.iter().any(|step| {
            matches!(
                step,
                plan::Step::QueueBackupInventory {
                    rescan: Some(_),
                    ..
                }
            )
        })
    {
        return Ok(());
    }
    Err(bad(
        "The backup rescan could not be planned: the Data store's backup steps are not in this plan (see a plan without the rescan for why).",
    ))
}

/// `instance_plan`'s `release`: the custom domains and mail zones to give up, or none.
fn release_arg(value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(names) => names
            .iter()
            .map(|name| {
                name.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| bad("release lists host names and zones, as strings."))
            })
            .collect(),
        _ => Err(bad("release lists host names and zones, as strings.")),
    }
}

impl Instances {
    /// The steps that release `names` (docs/plans/tenant-zone-ownership.md), read from what
    /// the account has now.
    async fn release_steps(
        &self,
        account: &pigeon_core::Account,
        instance: &Instance,
        kept: &plan::Ledger,
        names: &[String],
    ) -> Result<Vec<plan::Step>> {
        let names = release::wanted(instance, kept, names).map_err(|why| bad(&why))?;
        let mut live = release::Live::default();
        for name in &names {
            if kept.domains.contains(name) {
                let listed = pigeon_core::workers::custom_domains(account, name).await?;
                live.domains.push((name.clone(), listed));
            }
            if kept.email_zones.contains(name) {
                let zone = pigeon_core::zones::active(account, name).await?;
                live.zones.push((name.clone(), zone.id));
            }
        }
        release::steps(kept, &names, &live).map_err(|why| bad(&why))
    }
}

async fn keep_ledger(env: &Env, id: &str, l: &plan::Ledger) -> Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": plan::ledger_key(id), "value": serde_json::to_string(l)?, "ttl_ms": KEPT_MS }),
    )
    .await?;
    Ok(())
}

impl Instances {
    /// A linked instance, its account (refreshed), what is there and the plan for it.
    #[allow(clippy::too_many_arguments)]
    async fn planned(
        &self,
        cx: &Context<'_>,
        id: &str,
        browse_backfill: bool,
        catalog_cleanup: bool,
        backup_rescan: bool,
        release: &[String],
        stable: bool,
    ) -> Result<(
        Instance,
        pigeon_core::Account,
        Vec<plan::Step>,
        String,
        Option<tenancy::Reviewed>,
    )> {
        let env = cx.env;
        let instance = one(env, id)
            .await?
            .ok_or_else(|| bad(&format!("there is no instance {id}")))?;
        let wanted = match &instance.account {
            record::AccountRef::Linked {
                account_id: Some(a),
            } => a.clone(),
            record::AccountRef::Linked { account_id: None } => {
                return Err(bad(&format!(
                    "instance {id} names no account yet: link it, then set account.account_id"
                )));
            }
            record::AccountRef::Home => {
                return Err(bad(&format!(
                    "instance {id} runs in the platform's own account: it is planned with the \
                     home token"
                )));
            }
        };
        let group = tenancy::group(env, &wanted).await?;
        if instance.shared_sites && group.is_none() {
            return Err(bad(
                "This record and account do not have a matching Shared Sites admission.",
            ));
        }
        if let Some(group) = &group {
            group.prepare(&instance, &[]).map_err(tenancy::bad)?;
        }
        let linked_ms = if group.is_some() {
            Some(
                crate::linked::link(env, id)
                    .await?
                    .filter(|link| link.account_id == wanted)
                    .ok_or_else(|| bad("The independent Shared Sites OAuth link is missing."))?
                    .linked_ms,
            )
        } else {
            None
        };
        let account = crate::linked::account_for(env, &self.passkeys.host, id).await?;
        if account.id != wanted {
            return Err(bad(&format!(
                "instance {id} is linked to account {}, but its record names {wanted}",
                account.id
            )));
        }
        let reviewed_incumbent = group
            .as_ref()
            .and_then(|group| group.entry(id))
            .is_some_and(|owner| owner.review.is_some());
        let (mut seen, domain_ids) = observe(&account, &instance, reviewed_incumbent).await?;
        for mount in site_mount::configured(&instance) {
            let key = site_mount::applied_key(&mount.hostname, &mount.segment);
            let found = directory(env, "setting.get", json!({ "key": &key })).await?;
            if found.as_str() == Some(mount.applied_value(id).as_str()) {
                seen.applied_mounts.push(key);
            }
        }
        seen.subdomains = self.observe_subdomains(cx, &instance).await?;
        let owned = self.owned(cx, &instance);
        let kept = ledger(env, id).await?;
        if let Some(group) = &group {
            group
                .verify_observed(&instance, &kept, &seen, &domain_ids)
                .map_err(tenancy::bad)?;
            // Existing applications in a shared account require matching ownership and
            // namespace. Without the Containers grant, the data plan keeps the Worker as it is.
            if tenancy::ingest_app(&instance).is_some() {
                let granted = crate::linked::link(env, id).await?.and_then(|l| l.scope);
                if crate::linked::capability_refusal(
                    id,
                    data_ingest_runtime::SCOPE,
                    granted.as_deref(),
                )
                .is_none()
                {
                    let token = account
                        .bearer
                        .as_deref()
                        .ok_or_else(|| bad("the instance's account is not a linked one"))?;
                    group
                        .observe_container_apps(&instance, &kept, token)
                        .await?;
                }
            }
        }
        let jobs_audit = if !catalog_cleanup
            && let Some(group) = group.as_ref().filter(|g| g.is_incumbent(id))
        {
            crate::jobs_audit::incumbent_step(&account, group, &instance, &kept).await?
        } else {
            None
        };
        let caps = observe_capabilities(env, &account, &instance).await?;
        let data = if jobs_audit.is_some() {
            data_plan::DataParts::default()
        } else {
            self.linked_data(
                cx,
                &account,
                &instance,
                &kept,
                catalog_cleanup,
                backup_rescan,
                reviewed_incumbent,
            )
            .await?
        };
        // A capability's own Worker first (M5), so the instance Worker can bind it; the data
        // store's bucket, D1 and own Worker before the instance Worker, which may run it inline,
        // and its mail after (docs/plans/linked-data.md, decision 7).
        let mut steps = if catalog_cleanup {
            data.store
        } else {
            let mut steps = plan::capability_workers(&instance, &caps, &kept);
            steps.extend(data.store);
            steps.extend(plan::plan_with(
                &instance,
                &seen,
                &kept,
                owned.as_ref(),
                data.inline.as_ref(),
            ));
            steps.extend(data.rest);
            steps.extend(plan::capability_steps(&instance, &caps));
            steps
        };
        // A shared account tenant's ingest, compute and publisher slots need the account's one
        // Secrets Store: the first reviewed apply that needs it creates it
        // (docs/plans/shared-tenant-ingest.md).
        if !catalog_cleanup
            && (tenancy::needs_store(&instance)
                || group
                    .as_ref()
                    .is_some_and(|group| group.incumbent_needs_store(&instance)))
            && !steps
                .iter()
                .any(|step| matches!(step, plan::Step::CreateSecretsStore { .. }))
        {
            let granted = crate::linked::link(env, id).await?.and_then(|l| l.scope);
            if crate::linked::capability_refusal(id, "secrets", granted.as_deref()).is_none()
                && crate::secrets::linked_store(&account).await?.is_none()
            {
                steps.push(plan::Step::CreateSecretsStore {
                    name: crate::secrets::LINKED_STORE.into(),
                });
            }
        }
        if browse_backfill {
            let ready = crate::data_store::enabled(&instance)
                && !crate::data_store::inline(&instance)
                && data_ingest_runtime::configured(&instance).is_some();
            if !ready || group.as_ref().is_some_and(|group| !group.is_incumbent(id)) {
                return Err(bad(
                    "Catalog backfill needs an approved standalone Data Worker with an ingest runtime in a dedicated or reviewed incumbent account.",
                ));
            }
            if reviewed_incumbent
                && !steps
                    .iter()
                    .any(|step| matches!(step, plan::Step::UploadDataWorker { .. }))
            {
                let worker = crate::data_store::store_name(&instance);
                if !kept.workers.iter().any(|(name, _)| name == &worker) {
                    return Err(bad(
                        "Catalog backfill needs the incumbent's deployed Data Worker.",
                    ));
                }
                data_apply::verify_catalog_runtime(env, &instance).await?;
            }
            steps.push(plan::Step::StartBrowseBackfill);
        }
        if backup_rescan {
            rescan_planned(&steps)?;
        }
        if !release.is_empty() {
            steps.extend(
                self.release_steps(&account, &instance, &kept, release)
                    .await?,
            );
        }
        if let Some(step) = jobs_audit {
            steps.insert(0, step);
        }
        if reviewed_incumbent {
            for step in &mut steps {
                if let plan::Step::AdoptDomain {
                    hostname,
                    attachment,
                    ..
                } = step
                {
                    let zone_id = seen
                        .domains
                        .iter()
                        .find(|domain| domain.hostname == *hostname)
                        .and_then(|domain| domain.zone_id.clone())
                        .ok_or_else(|| bad("The custom domain has no reviewed incumbent zone."))?;
                    let provider_id = domain_ids
                        .iter()
                        .find(|(host, _)| host == hostname)
                        .and_then(|(_, id)| id.clone())
                        .ok_or_else(|| bad("The custom domain has no provider ID."))?;
                    *attachment = Some(tenancy::evidence::DomainEvidence {
                        hostname: hostname.clone(),
                        provider_id,
                        zone_id,
                    });
                }
            }
        }
        let proof = group
            .as_ref()
            .zip(linked_ms)
            .map(|(group, linked_ms)| {
                group
                    .prepare(&instance, &steps)
                    .map(|proof| tenancy::Reviewed::new(group, proof, linked_ms))
            })
            .transpose()
            .map_err(tenancy::bad)?;
        let digest = if stable {
            let base = plan::stable_digest(&instance, &account.id, &steps);
            proof.as_ref().map_or_else(
                || base.clone(),
                |proof| tenancy::stable_digest(&base, proof),
            )
        } else {
            let base = plan::digest(&instance, &account.id, &steps);
            proof
                .as_ref()
                .map_or_else(|| base.clone(), |proof| tenancy::digest(&base, proof))
        };
        Ok((instance, account, steps, digest, proof))
    }

    /// A linked instance's data store and email steps (docs/plans/linked-data.md), read with
    /// its link's token. A link that lacks a scope `data` or `email` needs leaves both alone
    /// with why (re-link to enable), and the site's steps still apply.
    #[allow(clippy::too_many_arguments)]
    async fn linked_data(
        &self,
        cx: &Context<'_>,
        account: &pigeon_core::Account,
        instance: &Instance,
        kept: &plan::Ledger,
        catalog_cleanup: bool,
        backup_rescan: bool,
        reviewed_incumbent: bool,
    ) -> Result<data_plan::DataParts> {
        if backup_rescan && !crate::data_store::enabled(instance) {
            return Err(bad(
                "A backup rescan needs the Data store and its B2 backup; the record enables neither.",
            ));
        }
        if catalog_cleanup
            && (!crate::data_store::enabled(instance) || crate::data_store::inline(instance))
        {
            return Err(bad("Catalog cleanup needs a standalone Data Worker."));
        }
        if !crate::data_store::enabled(instance) {
            return Ok(data_plan::DataParts::default());
        }
        let granted = crate::linked::link(cx.env, &instance.id)
            .await?
            .and_then(|l| l.scope);
        let mut wanted = vec![crate::data_store::NAME];
        let backup = crate::data_store::backup(instance);
        // An export alone runs on the backup queue and keeps its key in the Secrets Store.
        let queued = crate::data_store::queued(instance);
        if queued {
            wanted.push(crate::data_store::BACKUP_SCOPES);
        }
        if queued || crate::ingest::connections::uses_owned_credentials(instance) {
            wanted.push("secrets");
        }
        if data_mint::wanted(instance) && backup.is_none() {
            wanted.push("secrets");
        }
        if data_mint::mints(instance) {
            wanted.push(data_mint::SCOPE);
        }
        if data_ingest_runtime::configured(instance).is_some() {
            wanted.push(data_ingest_runtime::SCOPE);
        }
        if crate::email::enabled(instance) {
            wanted.push(crate::email::NAME);
        }
        // The link is not itself a one-zone credential. A tenant mail apply uses its
        // account-token grant to mint a short-lived token for the approved routing rule.
        if instance.shared_sites
            && crate::email::enabled(instance)
            && crate::linked::grants(granted.as_deref(), "account-api-tokens.write") == Some(false)
        {
            return Ok(data_plan::DataParts {
                store: vec![plan::Step::Blocked {
                    why: format!(
                        "Re-link {} with Account API Tokens Write: tenant Email Routing needs a token scoped to the claimed hostname's zone.",
                        instance.id
                    ),
                }],
                ..Default::default()
            });
        }
        let refused: Vec<plan::Step> = wanted
            .iter()
            .filter_map(|c| {
                crate::linked::capability_refusal(&instance.id, c, granted.as_deref()).map(|why| {
                    plan::Step::Keep {
                        what: "capability".into(),
                        name: c.to_string(),
                        why,
                    }
                })
            })
            .collect();
        if !refused.is_empty() {
            return Ok(data_plan::DataParts {
                store: refused,
                ..Default::default()
            });
        }
        let token = account
            .bearer
            .as_deref()
            .ok_or_else(|| bad("the instance's account is not a linked one"))?;
        if queued || crate::data_store::mail_import_audit_bucket(instance).is_some() {
            crate::data_store::verify_data_jobs_audit(account, instance).await?;
        }
        // The linked store is read for the B2 backup key and for source keys kept in the
        // owning account; without its id the slot lookups find nothing.
        let owned_sources = !crate::ingest::connections::owned_bindings(instance)?.is_empty();
        let can_create_store = reviewed_incumbent
            && !catalog_cleanup
            && backup.is_none()
            && (owned_sources || data_mint::mints(instance));
        let secrets_store = if queued || owned_sources || can_create_store {
            match crate::secrets::linked_store(account).await? {
                Some(store) => store,
                None if can_create_store => {
                    return Ok(data_plan::DataParts {
                        store: vec![plan::Step::CreateSecretsStore {
                            name: crate::secrets::LINKED_STORE.into(),
                        }],
                        ..Default::default()
                    });
                }
                None => {
                    return Err(bad(
                        "Set up the linked instance's Secrets Store for its Data keys.",
                    ));
                }
            }
        } else {
            String::new()
        };
        let built = data_apply::artifact(cx.account).await?;
        let group = if (reviewed_incumbent && owned_sources)
            || crate::email::tenant_apex(instance).is_some()
        {
            tenancy::group(cx.env, &account.id).await?
        } else {
            None
        };
        let mut seen = data_apply::observe(
            token,
            &account.id,
            &secrets_store,
            instance,
            built.as_ref(),
            group.as_ref(),
        )
        .await
        .map_err(|e| {
            bad(&crate::linked::explain(
                &instance.id,
                "data",
                &e.to_string(),
            ))
        })?;
        data_apply::observe_reach(cx.env, token, &account.id, instance, &mut seen).await;
        if catalog_cleanup {
            if seen.bound_catalog.is_some() {
                let cleanup =
                    crate::data_store::catalog_cleanup_status(cx.env, instance, None).await?;
                seen.catalog_cleanup_supported = cleanup.is_some();
                seen.catalog_cleanup_active = cleanup.is_some_and(|status| status.active());
            }
            data_apply::observe_archive_maintenance(token, &account.id, &mut seen).await?;
            let store = data_plan::catalog_cleanup(instance, &seen, kept);
            if store.iter().any(plan::Step::changes) {
                data_apply::verify_catalog_runtime(cx.env, instance).await?;
            }
            return Ok(data_plan::DataParts {
                store,
                ..Default::default()
            });
        }
        if data_mint::wanted(instance) && seen.bucket_exists && !crate::data_store::inline(instance)
        {
            let bucket = crate::data_store::store_name(instance);
            let expected = data_mint::expected(instance, kept);
            if data_mint::mints(instance) {
                // A minted credential whose slot is gone is minted again, not refused.
                if expected.is_some() {
                    seen.publisher = data_publisher::observe(account, instance, &bucket, expected)
                        .await
                        .ok();
                }
                seen.mint_store = crate::secrets::linked_store(account).await?;
                seen.mint_due = data_mint::due(
                    kept.multipart.as_ref(),
                    &bucket,
                    seen.publisher.is_some(),
                    worker::js_sys::Date::now() as i64,
                );
            } else {
                seen.publisher =
                    Some(data_publisher::observe(account, instance, &bucket, expected).await?);
            }
        }
        if let Some(publisher) = seen.publisher.clone() {
            (seen.multipart_lifecycle, seen.stale_publisher_slots) =
                data_publisher::observe_upkeep(account, instance, &publisher).await?;
        }
        seen.scaleway_compute =
            crate::ingest::scaleway_compute::registry(cx.env, &instance.id).await?;
        if let Some(registry) = &seen.scaleway_compute {
            crate::ingest::scaleway_compute::verify_registry(account, &instance.id, registry)
                .await?;
        }
        seen.digitalocean_compute =
            crate::ingest::digitalocean_compute::registry(cx.env, &instance.id).await?;
        if let Some(registry) = &seen.digitalocean_compute {
            crate::ingest::digitalocean_compute::verify_registry(account, &instance.id, registry)
                .await?;
        }
        Ok(data_plan::data_parts_with(
            instance,
            &seen,
            kept,
            None,
            backup_rescan,
        ))
    }

    /// What is platform-owned for `instance`: `None` for a linked one.
    fn owned(&self, cx: &Context<'_>, instance: &Instance) -> Option<plan::PlatformOwned> {
        let reserved = self.reserved(cx);
        let workers = self.workers(cx);
        let rules = Rules {
            platform_zone: &self.zone,
            reserved_labels: &reserved,
            reserved_workers: &workers,
            platform_worker: cx.hosted.worker,
        };
        plan::platform_owned(instance, &rules)
    }

    /// The home instance's plan, read with the home token's `account`: the steps, their digest
    /// (bound to the platform's own account) and what is platform-owned.
    async fn home_planned(
        &self,
        cx: &Context<'_>,
        instance: &Instance,
        account: &pigeon_core::Account,
    ) -> Result<(Vec<plan::Step>, String, Option<plan::PlatformOwned>)> {
        let owned = self.owned(cx, instance);
        let platform_worker = instance
            .worker
            .as_deref()
            .is_some_and(|w| owned.as_ref().is_some_and(|o| o.worker(w)));
        let seen = observe_home(account, instance, &self.zone, platform_worker).await?;
        let steps = plan::plan(
            instance,
            &seen,
            &ledger(cx.env, &instance.id).await?,
            owned.as_ref(),
        );
        let digest = plan::digest(instance, &account.id, &steps);
        Ok((steps, digest, owned))
    }

    /// The data store's and email's steps for `instance` (`data_plan::data_steps`), read with
    /// a `data_home` token (`data_apply`), and the newest data Worker build. None when the record
    /// does not enable the store; a linked instance's are `linked_data`'s.
    async fn data_planned(
        &self,
        cx: &Context<'_>,
        instance: &Instance,
        backup_rescan: bool,
    ) -> Result<(Vec<plan::Step>, Option<data_plan::Artifact>)> {
        if backup_rescan && !crate::data_store::enabled(instance) {
            return Err(bad(
                "A backup rescan needs the Data store and its B2 backup; the record enables neither.",
            ));
        }
        if !crate::data_store::enabled(instance) {
            return Ok((Vec::new(), None));
        }
        if instance.account != record::AccountRef::Home {
            return Ok((
                vec![plan::Step::Blocked {
                    why: "a linked instance's data store is planned with its link \
                          (`linked_data`), not with the home token"
                        .into(),
                }],
                None,
            ));
        }
        let built = data_apply::artifact(cx.account).await?;
        let zone = crate::email::domain(instance).unwrap_or_else(|| self.zone.clone());
        let zone_id = pigeon_core::zones::active(cx.account, &zone)
            .await
            .map(|z| z.id)
            .unwrap_or_default();
        let owned = self.owned(cx, instance);
        let kept = ledger(cx.env, &instance.id).await?;
        let b = built.as_ref();
        let steps = data_apply::with_token(cx.account, &zone_id, |token| async move {
            let mut seen = data_apply::observe(
                &token,
                &cx.account.id,
                &cx.account.secrets_store,
                instance,
                b,
                None,
            )
            .await?;
            data_apply::observe_reach(cx.env, &token, &cx.account.id, instance, &mut seen).await;
            Ok(data_plan::data_steps_with(
                instance,
                &seen,
                &kept,
                owned.as_ref(),
                backup_rescan,
            ))
        })
        .await?;
        Ok((steps, built))
    }

    /// Applies the approved data steps with a `data_home` token, keeping the ledger as each is
    /// done.
    async fn data_run(
        &self,
        cx: &Context<'_>,
        instance: &Instance,
        steps: &[plan::Step],
        built: Option<&data_plan::Artifact>,
    ) -> Result<Vec<String>> {
        let zone = crate::email::domain(instance).unwrap_or_else(|| self.zone.clone());
        let zone_id = pigeon_core::zones::active(cx.account, &zone)
            .await
            .map(|z| z.id)
            .unwrap_or_default();
        let mut l = ledger(cx.env, &instance.id).await?;
        let lines = data_apply::with_token(cx.account, &zone_id, |token| {
            let l = &mut l;
            async move {
                let apply = data_apply::Apply {
                    env: cx.env,
                    parent: cx.account,
                    token: &token,
                    account_id: &cx.account.id,
                    secrets_store: &cx.account.secrets_store,
                    built,
                    shared_token: None,
                    operation_id: None,
                };
                data_apply::run(&apply, instance, steps, l).await
            }
        })
        .await;
        // What was done is pigeon's, even when a later step failed.
        keep_ledger(cx.env, &instance.id, &l).await?;
        lines
    }

    /// Runs `work` with the home token: minted from the parent token for purpose
    /// `instance_home`, scoped to the platform zone, and revoked after `work`, whether it
    /// succeeded or not. Refuses before any work when the purpose or the parent token's
    /// permissions are missing.
    async fn with_home<F, Fut, T>(&self, cx: &Context<'_>, work: F) -> Result<T>
    where
        F: FnOnce(pigeon_core::Account) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let zone_id = pigeon_core::zones::active(cx.account, &self.zone)
            .await
            .map(|z| z.id)
            .unwrap_or_default();
        home::with_token(
            cx.account,
            crate::split::purpose_permissions(home::PURPOSE),
            &zone_id,
            &cx.account.id,
            &cx.account.secrets_store,
            work,
        )
        .await
    }

    /// Each Subdomain target as the platform's own account has it. Reads only.
    async fn observe_subdomains(
        &self,
        cx: &Context<'_>,
        instance: &Instance,
    ) -> Result<Vec<plan::SeenSubdomain>> {
        let labels: Vec<&str> = instance
            .sites
            .iter()
            .flat_map(|s| s.targets.iter())
            .filter_map(|t| match t {
                record::Target::Subdomain { label } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        if labels.is_empty() {
            return Ok(Vec::new());
        }
        let zone_id = pigeon_core::zones::active(cx.account, &self.zone)
            .await
            .ok()
            .map(|z| z.id);
        let mut out = Vec::new();
        for label in labels {
            let hostname = format!("{label}.{}", self.zone);
            let service = pigeon_core::workers::custom_domains(cx.account, &hostname)
                .await?
                .iter()
                .find(|d| d["hostname"].as_str() == Some(hostname.as_str()))
                .and_then(|d| d["service"].as_str())
                .map(str::to_string);
            let key = plan::subdomain_key(&hostname);
            let upstream = match directory(cx.env, "setting.get", json!({ "key": key })).await? {
                Value::String(u) => Some(u),
                _ => None,
            };
            out.push(plan::SeenSubdomain {
                hostname,
                zone_id: zone_id.clone(),
                worker: SITES_WORKER.to_string(),
                service,
                upstream,
            });
        }
        Ok(out)
    }

    /// `instance_plan`: the dry run, and an approval when there is something to apply.
    async fn plan(&self, cx: &Context<'_>, args: &Value) -> Result<Value> {
        let caller = cx
            .caller
            .ok_or_else(|| bad("planning needs a known caller"))?;
        let person = caller
            .acting_for
            .as_ref()
            .ok_or_else(|| bad("the caller acts for no person who could approve this"))?;
        let id = arg(args, "instance")?;
        let preview = args["preview_only"] == true;
        let expected = args
            .get("expected_fingerprint")
            .map(|value| {
                value
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| bad("Expected a plan fingerprint from a preview."))
            })
            .transpose()?;
        let browse_backfill = args
            .get("data_browse_backfill")
            .map(Value::as_bool)
            .unwrap_or(Some(false))
            .ok_or_else(|| bad("Data browse backfill must be true or false."))?;
        let catalog_cleanup = args
            .get("data_catalog_cleanup")
            .map(Value::as_bool)
            .unwrap_or(Some(false))
            .ok_or_else(|| bad("Data catalog cleanup must be true or false."))?;
        if browse_backfill && catalog_cleanup {
            return Err(bad("Request catalog cleanup and replay in separate plans."));
        }
        let backup_rescan = args
            .get("data_backup_rescan")
            .map(Value::as_bool)
            .unwrap_or(Some(false))
            .ok_or_else(|| bad("Data backup rescan must be true or false."))?;
        if backup_rescan && (browse_backfill || catalog_cleanup) {
            return Err(bad(
                "Request a backup rescan in its own plan, apart from catalog replay or cleanup.",
            ));
        }
        let release = release_arg(&args["release"])?;
        if !release.is_empty() && (backup_rescan || browse_backfill || catalog_cleanup) {
            return Err(bad(
                "Request a release in its own plan, apart from catalog replay, cleanup or a \
                 backup rescan.",
            ));
        }
        if browse_backfill || catalog_cleanup {
            crate::data_browse::require_backfill_owner(cx.env, person, id).await?;
        }
        let (instance, account_id, steps, digest) = match one(cx.env, id).await? {
            Some(home) if home.account == record::AccountRef::Home => {
                if !release.is_empty() {
                    return Err(bad(
                        "A release is for an instance in a linked account; the home instance \
                         keeps its zones.",
                    ));
                }
                if browse_backfill || catalog_cleanup {
                    return Err(bad(
                        "Catalog replay and cleanup currently use a linked standalone Data Worker.",
                    ));
                }
                let h = &home;
                let (mut steps, account_id) = self
                    .with_home(cx, |account| async move {
                        let (steps, _, _) = self.home_planned(cx, h, &account).await?;
                        Ok((steps, account.id))
                    })
                    .await?;
                // The data store's and email's steps (docs/plans/email.md), read with their
                // own token; the digest binds both lists.
                let (data, _) = self.data_planned(cx, h, backup_rescan).await?;
                if backup_rescan {
                    rescan_planned(&data)?;
                }
                steps.extend(data);
                let digest = plan::stable_digest(h, &account_id, &steps);
                (home, cx.account.id.clone(), steps, digest)
            }
            _ => {
                let (instance, account, steps, digest, _) = self
                    .planned(
                        cx,
                        id,
                        browse_backfill,
                        catalog_cleanup,
                        backup_rescan,
                        &release,
                        true,
                    )
                    .await?;
                (instance, account.id, steps, digest)
            }
        };
        let mut lines = plan::describe(&steps);
        let cleanup_running = !catalog_cleanup
            && instance.account != record::AccountRef::Home
            && crate::data_store::enabled(&instance)
            && !crate::data_store::inline(&instance)
            && crate::data_store::catalog_cleanup_status(cx.env, &instance, None)
                .await
                .is_ok_and(|status| status.is_some_and(|status| status.active()));
        if cleanup_running {
            lines.push(json!(data_plan::CATALOG_CLEANUP_RUNNING));
        }
        // Each step's kind, so the approval shows what changes (docs/plans/plan-changes-only.md).
        let (kinds, unchanged) = plan::shown(&steps);
        // The record's redirects as the plan serves them, and that removing one detaches nothing.
        let shown = (!instance.redirects.is_empty())
            .then(|| json!({ "hosts": redirects::lines(&instance), "note": plan::REDIRECTS_NOTE }));
        let with_redirects = |mut out: Value| {
            out["steps"] = json!(kinds);
            out["unchanged"] = json!(unchanged);
            if let Some(r) = &shown {
                out["redirects"] = r.clone();
            }
            out
        };
        if steps.iter().any(plan::Step::stops)
            || cleanup_running && steps.iter().any(data_plan::excludes_catalog_cleanup)
        {
            return Ok(with_redirects(
                json!({ "instance": id, "plan": lines, "applies": false,
                "note": "Something is in the way; nothing was asked or changed." }),
            ));
        }
        if !steps.iter().any(plan::Step::changes) {
            // A capability left alone for want of a re-link is not "in place".
            let note = if steps.iter().any(plan::Step::awaits_relink) {
                "Nothing can change yet: a capability waits on a re-link (see the plan)."
            } else {
                "Everything is already in place."
            };
            return Ok(with_redirects(
                json!({ "instance": id, "plan": lines, "applies": false, "note": note }),
            ));
        }
        if let Some(tables) = steps.iter().find_map(|step| match step {
            plan::Step::DropLegacyCatalog { tables, .. } if !tables.is_empty() => Some(tables),
            _ => None,
        }) {
            let stats = crate::data_store::database_stats(cx.env, &instance, None)
                .await
                .map_err(|_| bad("Could not measure the legacy tables. Verify the deployed Data Worker supports database stats, then request cleanup again."))?;
            lines.extend(data_plan::catalog_cleanup_measurements(tables, &stats));
        }
        if preview {
            return Ok(with_redirects(json!({
                "instance": id, "plan": lines, "applies": true, "fingerprint": digest,
                "note": "Preview only. No approval was created."
            })));
        }
        if expected.is_some_and(|expected| expected != digest) {
            return Err(bad(
                "The live plan changed since the preview. No approval was created.",
            ));
        }
        let kind = pigeon_core::approval::Kind::LinkedPlan;
        let made = directory(
            cx.env,
            "approval.create",
            json!({
                "kind": kind.name(),
                "subject": id,
                "digest": digest,
                "summary": { "instance": id, "account_id": account_id,
                             "version": instance.version, "plan": lines,
                             "steps": kinds, "unchanged": unchanged },
                "payload": { "steps": steps, "data_browse_backfill": browse_backfill, "data_catalog_cleanup": catalog_cleanup, "data_catalog_cleanup_background": catalog_cleanup, "data_backup_rescan": backup_rescan, "release": release, "fingerprint_version": 2 },
                "caller_id": caller.user.id,
                "approver_id": person.id,
            }),
        )
        .await?;
        Ok(with_redirects(json!({
            "instance": id,
            "plan": lines,
            "applies": true,
            "approval": made["record"]["id"],
            "waits_until_ms": made["record"]["expires_ms"],
            "fingerprint": digest,
            "note": "Nothing changes until the person approves this plan on the console's \
                     Approvals tab; then the platform applies it once, as you (instance_apply), \
                     if the account still gives the same plan. approvals_status {id: <this \
                     approval>} says how it went.",
        })))
    }

    /// `instance_apply`: the approved plan, if the account still gives the same one. The home
    /// instance's is read and applied with the home token, revoked after, and refused outright
    /// when anything in it is platform-owned.
    async fn apply(&self, cx: &Context<'_>, args: &Value) -> Result<Value> {
        let caller = cx
            .caller
            .ok_or_else(|| bad("applying needs a known caller"))?;
        // Not "approval": the passkey gate takes that argument for itself.
        let approval_id = arg(args, "plan")?;
        let got = directory(cx.env, "approval.get", json!({ "id": approval_id })).await?;
        let id = got["subject"]
            .as_str()
            .filter(|_| {
                got["kind"] == "linked_plan"
                    && !retiring::is_retire(&got)
                    && !renaming::is_rename(&got)
                    && !sites_migration::is_stage(&got["payload"])
            })
            .ok_or_else(|| bad(&format!("there is no plan approval {approval_id}")))?
            .to_string();
        let browse_backfill = got["payload"]["data_browse_backfill"] == true;
        let catalog_cleanup = got["payload"]["data_catalog_cleanup"] == true;
        let backup_rescan = got["payload"]["data_backup_rescan"] == true;
        let release = release_arg(&got["payload"]["release"])?;
        let stable = got["payload"]["fingerprint_version"] == 2;
        if browse_backfill || catalog_cleanup {
            let person = crate::users::person_of(caller)
                .ok_or_else(|| bad("Catalog replay and cleanup need an instance owner."))?;
            crate::data_browse::require_backfill_owner(cx.env, person, &id).await?;
        }
        // A consumed approval can confirm a job the Worker already accepted, even after
        // its tables have vanished or a later cleanup has started.
        let used_cleanup = catalog_cleanup
            && got["state"] == "used"
            && got["caller_id"].as_str() == Some(caller.user.id.as_str());
        if used_cleanup
            && let Some(instance) = one(cx.env, &id).await?
            && let Some(status) =
                crate::data_store::catalog_cleanup_status(cx.env, &instance, Some(approval_id))
                    .await?
            && status.operation_id.as_deref() == Some(approval_id)
        {
            return Ok(json!({"instance": id, "catalog_cleanup": status}));
        }
        if let Some(home) = one(cx.env, &id)
            .await?
            .filter(|i| i.account == record::AccountRef::Home)
        {
            let h = &home;
            return self
                .with_home(cx, |account| async move {
                    let (steps, _, owned) = self.home_planned(cx, h, &account).await?;
                    let (data, built) = self.data_planned(cx, h, backup_rescan).await?;
                    let mut all = steps.clone();
                    all.extend(data.iter().cloned());
                    let digest = if stable {
                        plan::stable_digest(h, &account.id, &all)
                    } else {
                        plan::digest(h, &account.id, &all)
                    };
                    if let Some(why) = plan::home_refusal(&steps, owned.as_ref()) {
                        return Err(bad(&format!(
                            "the home plan does not run: {why}. Nothing was changed."
                        )));
                    }
                    if let Some(why) = data_plan::data_refusal(h, &data, owned.as_ref()) {
                        return Err(bad(&format!(
                            "the home plan does not run: {why}. Nothing was changed."
                        )));
                    }
                    take(cx, approval_id, &digest, &caller.user.id).await?;
                    let mut out = self.run(cx, h, &account, &steps, None, approval_id).await?;
                    if data.iter().any(plan::Step::changes) {
                        out["data"] = json!(self.data_run(cx, h, &data, built.as_ref()).await?);
                    }
                    Ok(out)
                })
                .await;
        }
        let (instance, account, steps, digest, proof) = self
            .planned(
                cx,
                &id,
                browse_backfill,
                catalog_cleanup,
                backup_rescan,
                &release,
                stable,
            )
            .await?;
        if let Some(why) = data_plan::data_refusal(&instance, &steps, None) {
            return Err(bad(&format!(
                "the plan does not run: {why}. Nothing was changed."
            )));
        }
        // A lost start may leave a valid consumed approval with no Worker operation. Allow
        // only the original caller to re-send an identical, nonempty cleanup plan. Release-only
        // and ordinary plans still take a fresh approved record exactly once.
        let retry_cleanup = used_cleanup
            && got["payload"]["data_catalog_cleanup_background"] == true
            && got["expires_ms"]
                .as_i64()
                .is_some_and(|expires| expires > worker::js_sys::Date::now() as i64)
            && got["digest"].as_str() == Some(digest.as_str())
            && matches!(
                steps.iter().filter(|step| step.changes()).collect::<Vec<_>>().as_slice(),
                [plan::Step::DropLegacyCatalog { tables, .. }] if !tables.is_empty()
            );
        let catalog_maintenance = steps.iter().any(|step| {
            matches!(
                step,
                plan::Step::DropLegacyCatalog { .. }
                    | plan::Step::UploadDataWorker {
                        catalog: Some(_),
                        ..
                    }
            )
        });
        let excludes_cleanup = steps.iter().any(data_plan::excludes_catalog_cleanup);
        let Some(proof) = proof else {
            return tenancy::conversion::dedicated_write(
                cx.env,
                &id,
                &account.id,
                Some(instance.version),
                async {
                    if excludes_cleanup {
                        data_apply::require_catalog_cleanup_inactive(cx.env, &instance, &account)
                            .await?;
                    }
                    if catalog_maintenance {
                        crate::jobs::require_ingest_quiescent(cx.env, &instance, &account).await?;
                    }
                    if !retry_cleanup {
                        take(cx, approval_id, &digest, &caller.user.id).await?;
                    }
                    self.run(cx, &instance, &account, &steps, None, approval_id)
                        .await
                },
            )
            .await;
        };
        // Rejected plans must not acquire a reservation and advance the inventory revision.
        // The Directory still checks the approval again when it is consumed under the live lock.
        if got["digest"].as_str() != Some(digest.as_str()) {
            return Err(bad(
                "The live instance plan differs from the approved fingerprint. Preview the current plan before requesting a new approval.",
            ));
        }
        let token = pigeon_core::webauthn::random()?;
        tenancy::success(
            directory(
                cx.env,
                "cf.tenancy.reserve",
                json!({"proof":proof.proof,"linked_ms":proof.linked_ms,"token":token}),
            )
            .await?,
        )?;
        let outcome = async {
            if excludes_cleanup {
                data_apply::require_catalog_cleanup_inactive(cx.env, &instance, &account).await?;
            }
            if catalog_maintenance {
                crate::jobs::require_ingest_quiescent(cx.env, &instance, &account).await?;
            }
            if !retry_cleanup {
                take(cx, approval_id, &digest, &caller.user.id).await?;
            }
            self.run(cx, &instance, &account, &steps, Some(&token), approval_id)
                .await
        }
        .await;
        let released = directory(
            cx.env,
            "cf.tenancy.finish",
            json!({"account":account.id,"token":token}),
        )
        .await
        .and_then(tenancy::success);
        match (outcome, released) {
            (Ok(result), Ok(())) => Ok(result),
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    }

    /// Applies each changing step of `steps` in `account`, in order, recording each in
    /// instance `id`'s ledger as it is done.
    async fn run(
        &self,
        cx: &Context<'_>,
        instance: &Instance,
        account: &pigeon_core::Account,
        steps: &[plan::Step],
        shared_token: Option<&str>,
        approval_id: &str,
    ) -> Result<Value> {
        use pigeon_core::{r2, workers};
        let id = instance.id.as_str();
        let mut l = ledger(cx.env, id).await?;
        let mut done = Vec::new();
        // The data store's build, when a step uploads it (docs/plans/linked-data.md).
        let built = if steps
            .iter()
            .any(|s| matches!(s, plan::Step::UploadDataWorker { .. }))
        {
            data_apply::artifact(cx.account).await?
        } else {
            None
        };
        let secrets_store = if (crate::data_store::queued(instance)
            || !crate::ingest::connections::owned_bindings(instance)?.is_empty())
            && steps
                .iter()
                .any(|s| matches!(s, plan::Step::UploadDataWorker { .. }))
        {
            crate::secrets::linked_store(account)
                .await?
                .ok_or_else(|| bad("The linked instance's Secrets Store disappeared."))?
        } else {
            String::new()
        };
        for step in steps.iter().filter(|s| s.changes()) {
            if data_step(step) {
                // A linked instance's data and mail steps, with its link's token.
                let token = account
                    .bearer
                    .as_deref()
                    .ok_or_else(|| bad("the instance's account is not a linked one"))?;
                // A linked bearer can span the whole account. Never use it to write a
                // tenant's zone rules. Resolve the approved name to its exact zone ID
                // again before minting, then discard the one-zone credential.
                let scoped = match step {
                    plan::Step::CreateEmailRule { zone, zone_id, .. } if instance.shared_sites => {
                        Some(
                            tenant_mail_token(instance, &account.id, token, zone, zone_id, false)
                                .await?,
                        )
                    }
                    plan::Step::EnableEmailRouting { zone, zone_id, .. }
                    | plan::Step::SetCatchAll { zone, zone_id, .. }
                        if instance.shared_sites =>
                    {
                        let group = tenancy::group(cx.env, &account.id).await?;
                        if !group.is_some_and(|group| {
                            shared_token.is_some_and(|active| {
                                group.owns_active_tenant_zone(id, active, zone, zone_id)
                            })
                        }) {
                            return Err(bad(
                                "The tenant's approved zone ownership changed; plan again.",
                            ));
                        }
                        Some(
                            tenant_mail_token(instance, &account.id, token, zone, zone_id, true)
                                .await?,
                        )
                    }
                    _ => None,
                };
                let apply = data_apply::Apply {
                    env: cx.env,
                    parent: cx.account,
                    token: scoped.as_ref().map_or(token, |m| &m.value),
                    account_id: &account.id,
                    secrets_store: &secrets_store,
                    built: built.as_ref(),
                    shared_token,
                    operation_id: Some(approval_id),
                };
                let lines =
                    data_apply::run(&apply, instance, std::slice::from_ref(step), &mut l).await;
                let revoked = if let Some(minted) = scoped {
                    pigeon_core::tokens::revoke(token, &account.id, &minted.id).await
                } else {
                    Ok(())
                };
                keep_ledger(cx.env, id, &l).await?;
                done.extend(lines?);
                revoked.map_err(|_| bad("The tenant mail step succeeded but token revocation failed; the one-zone token expires in 5 minutes."))?;
                continue;
            }
            let outcome = match step {
                plan::Step::CreateJobsAuditBucket { name } => {
                    let bucket = r2::Bucket {
                        name: name.clone(),
                        jurisdiction: None,
                    };
                    if shared_token.is_none() || !r2::ensure_bucket(account, &bucket).await?.created
                    {
                        return Err(bad(
                            "The Jobs audit bucket is outside the approved apply or appeared before creation.",
                        ));
                    }
                    format!("created private Jobs audit bucket {name}")
                }
                plan::Step::CreateBucket {
                    name, jurisdiction, ..
                } => {
                    let b = r2::Bucket {
                        name: name.clone(),
                        jurisdiction: jurisdiction.clone(),
                    };
                    let e = r2::ensure_bucket(account, &b).await?;
                    if !e.created {
                        return Err(bad(&format!(
                            "bucket {name} appeared before pigeon created it; it is not \
                             recorded as pigeon's, and the steps after it were not tried"
                        )));
                    }
                    format!("created bucket {name}")
                }
                plan::Step::UploadWorker {
                    name,
                    bucket,
                    jurisdiction,
                    replaces,
                    origin,
                    redirects,
                    data,
                    mounts,
                    ..
                } => {
                    let mut bindings = Vec::new();
                    if let Some(bucket) = bucket {
                        if shared_token.is_some() {
                            r2::require_private_bucket(
                                account,
                                &r2::Bucket {
                                    name: bucket.clone(),
                                    jurisdiction: jurisdiction.clone(),
                                },
                            )
                            .await?;
                        }
                        bindings.push(workers::Binding::R2 {
                            name: plan::SITE_BINDING.into(),
                            bucket: bucket.clone(),
                            jurisdiction: jurisdiction.clone(),
                        });
                    }
                    let module = if let Some(upstream) = origin.as_deref() {
                        let bucket = bucket
                            .as_deref()
                            .ok_or_else(|| bad("a protected origin needs its site's bucket"))?;
                        let site = instance
                            .sites
                            .first()
                            .ok_or_else(|| bad("missing protected site"))?;
                        // SITE_KEY, as pigeon-sites derives it (docs/plans/caller-keys.md,
                        // step 4).
                        let key = pigeon_core::secrets_store::site_key(cx.env).await?;
                        bindings.push(workers::Binding::Secret {
                            name: plan::ORIGIN_KEY_BINDING.into(),
                            text: pigeon_core::site_auth::origin_key(
                                &key, id, &site.name, bucket, upstream,
                            ),
                        });
                        plan::protected_site_worker()
                    } else {
                        plan::SITE_WORKER.to_string()
                    };
                    // Each capability placed in its own Worker (M5), by Service Binding.
                    for (binding, service) in plan::services(instance) {
                        bindings.push(workers::Binding::Service {
                            name: binding,
                            service,
                        });
                    }
                    // The redirect hosts are answered first, by the script in front of the site.
                    let module = match redirects {
                        Some(map) => {
                            bindings.push(workers::Binding::Text {
                                name: redirects::BINDING.into(),
                                text: map.clone(),
                            });
                            redirects::wrap(&module)
                        }
                        None => module,
                    };
                    let module = if mounts.is_empty() {
                        module
                    } else {
                        let signing = if mounts.iter().any(|mount| mount.auth.is_some()) {
                            bindings.push(workers::Binding::Text {
                                name: site_mount::AUTH_ORIGIN.into(),
                                text: format!("https://{}", self.passkeys.host),
                            });
                            Some(pigeon_core::secrets_store::site_key(cx.env).await?)
                        } else {
                            None
                        };
                        for mount in mounts {
                            if let (Some(secret), Some(key)) = (&mount.auth, &signing) {
                                bindings.push(workers::Binding::Secret {
                                    name: secret.clone(),
                                    text: pigeon_core::site_auth::mount_secret(
                                        key,
                                        id,
                                        &mount.site,
                                        &mount.hostname,
                                        &mount.segment,
                                    ),
                                });
                            }
                            let bucket = r2::Bucket {
                                name: mount.bucket.clone(),
                                jurisdiction: mount.jurisdiction.clone(),
                            };
                            r2::require_private_bucket(account, &bucket).await?;
                            bindings.push(workers::Binding::R2 {
                                name: mount.binding.clone(),
                                bucket: bucket.name,
                                jurisdiction: bucket.jurisdiction,
                            });
                        }
                        bindings.push(workers::Binding::Text {
                            name: site_mount::BINDING.into(),
                            text: serde_json::to_string(mounts)?,
                        });
                        site_mount::wrap(&module)
                    };
                    if shared_token.is_some() && workers::exists(account, name).await? != *replaces
                    {
                        return Err(bad("The shared Worker changed since the approved plan."));
                    }
                    match data {
                        // The store inline: the site module beside the data Worker's build.
                        Some(data) => {
                            data_apply::upload_inline(&data_apply::Inline {
                                env: cx.env,
                                parent: cx.account,
                                account,
                                instance,
                                worker: name,
                                site: &module,
                                bindings: &bindings,
                                data,
                            })
                            .await?;
                            format!("uploaded Worker {name}, with the data store inline")
                        }
                        None => {
                            workers::upload(
                                account,
                                name,
                                plan::COMPATIBILITY_DATE,
                                &bindings,
                                &module,
                            )
                            .await?;
                            format!("uploaded Worker {name}")
                        }
                    }
                }
                plan::Step::EnableWorkersDev { name } => {
                    let url = workers::enable_workers_dev(account, name).await?;
                    format!("preview at {url}")
                }
                plan::Step::UploadCapabilityWorker {
                    capability, name, ..
                } => {
                    let build = plan::LINKED_WORKERS
                        .iter()
                        .find(|w| w.capability == capability)
                        .ok_or_else(|| {
                            bad(&format!(
                                "{capability} has no Worker build for a linked account"
                            ))
                        })?;
                    workers::upload(account, name, plan::COMPATIBILITY_DATE, &[], build.module)
                        .await?;
                    format!("uploaded {capability}'s Worker {name}")
                }
                plan::Step::CreateSecretsStore { name } => {
                    let token = account
                        .bearer
                        .as_deref()
                        .ok_or_else(|| bad("the instance's account is not a linked one"))?;
                    let path = format!("/accounts/{}/secrets_store/stores", account.id);
                    let body = json!({ "name": name });
                    let made =
                        pigeon_core::cloudflare::call(token, Method::Post, &path, Some(&body))
                            .await
                            .map_err(|e| {
                                bad(&crate::linked::explain(id, "secrets", &e.to_string()))
                            })?;
                    if let Some(shared) = shared_token {
                        // The account's one store, recorded so no tenant creates another.
                        let store = match made["id"].as_str() {
                            Some(store) => Some(store.to_string()),
                            None => crate::secrets::linked_store(account).await?,
                        }
                        .ok_or_else(|| bad("Cloudflare answered no Secrets Store id"))?;
                        tenancy::success(
                            directory(
                                cx.env,
                                "cf.tenancy.store",
                                json!({
                                    "account": account.id, "instance": id, "token": shared,
                                    "store": store,
                                }),
                            )
                            .await?,
                        )?;
                    }
                    format!("created the Secrets Store {name}")
                }
                plan::Step::RegisterSiteMount { mount } => {
                    let key = site_mount::applied_key(&mount.hostname, &mount.segment);
                    let value = mount.applied_value(id);
                    if shared_token.is_some() {
                        let existing =
                            directory(cx.env, "setting.get", json!({ "key": &key })).await?;
                        if existing.as_str().is_some_and(|registered| {
                            serde_json::from_str::<Value>(registered)
                                .ok()
                                .and_then(|site| site["instance"].as_str().map(str::to_owned))
                                .as_deref()
                                != Some(id)
                        }) {
                            return Err(bad(
                                "This site path is already mounted. Review its ownership before changing it.",
                            ));
                        }
                    }
                    directory(
                        cx.env,
                        "setting.put",
                        json!({ "key": key, "value": value, "ttl_ms": KEPT_MS }),
                    )
                    .await?;
                    format!(
                        "registered https://{}/{}/ for site {}",
                        mount.hostname, mount.segment, mount.site
                    )
                }
                plan::Step::AttachDomain {
                    hostname,
                    zone_id,
                    worker,
                } => {
                    if let Some(token) = shared_token {
                        if !workers::custom_domains(account, hostname).await?.is_empty() {
                            return Err(bad("The shared custom domain changed since plan review."));
                        }
                        let provider_id = pigeon_core::custom_domain::attach_unoccupied(
                            account, zone_id, hostname, worker,
                        )
                        .await?;
                        tenancy::success(directory(cx.env, "cf.tenancy.domain", json!({
                            "account": account.id, "instance": id, "token": token, "hostname": hostname, "provider_id": provider_id
                        })).await?)?;
                    } else {
                        pigeon_core::custom_domain::attach(account, zone_id, hostname, worker)
                            .await?;
                    }
                    format!("{hostname} is served by Worker {worker}")
                }
                plan::Step::AdoptDomain {
                    hostname,
                    worker,
                    attachment,
                } => {
                    // Only recorded, never attached: re-read that the Worker still serves it.
                    let attached = workers::custom_domains(account, hostname).await?;
                    if let Some(token) = shared_token {
                        let expected = attachment
                            .as_ref()
                            .ok_or_else(|| bad("Review the custom domain again."))?;
                        let current = tenancy::evidence::exact_domain(
                            hostname,
                            worker,
                            &expected.zone_id,
                            &attached,
                        )?;
                        if &current != expected || !l.workers.iter().any(|(name, _)| name == worker)
                        {
                            return Err(bad(
                                "The custom domain or Worker changed since plan review.",
                            ));
                        }
                        tenancy::success(directory(cx.env, "cf.tenancy.domain", json!({
                            "account": account.id, "instance": id, "token": token, "hostname": hostname, "provider_id": current.provider_id
                        })).await?)?;
                    } else if !attached.iter().any(|domain| {
                        domain["hostname"].as_str() == Some(hostname)
                            && domain["service"].as_str() == Some(worker)
                    }) {
                        return Err(bad(&format!(
                            "{hostname} is no longer served by Worker {worker}; plan again"
                        )));
                    }
                    format!("{hostname} is recorded as served by Worker {worker}")
                }
                plan::Step::ReleaseDomain {
                    hostname,
                    attachment,
                } => {
                    // Exactly the approved attachment, or still none of the instance's.
                    let listed = workers::custom_domains(account, hostname).await?;
                    if !release::unchanged(hostname, attachment.as_ref(), &listed, &l) {
                        return Err(bad(&format!(
                            "{hostname}'s custom domain changed since the approved plan; plan \
                             again"
                        )));
                    }
                    let outcome = match attachment {
                        Some(plan::Release { worker, .. }) => {
                            pigeon_core::custom_domain::detach(account, hostname, worker).await?;
                            format!("{hostname} is no longer served by Worker {worker}")
                        }
                        None => format!("{hostname} is forgotten"),
                    };
                    if let Some(token) = shared_token {
                        tenancy::success(
                            directory(
                                cx.env,
                                "cf.tenancy.release",
                                json!({
                                    "account": account.id, "instance": id, "token": token,
                                    "hostname": hostname,
                                }),
                            )
                            .await?,
                        )?;
                    }
                    outcome
                }
                plan::Step::ReleaseMailZone { zone, zone_id } => {
                    if let Some(token) = shared_token {
                        tenancy::success(
                            directory(
                                cx.env,
                                "cf.tenancy.release",
                                json!({
                                    "account": account.id, "instance": id, "token": token,
                                    "zone": zone, "zone_id": zone_id,
                                }),
                            )
                            .await?,
                        )?;
                    }
                    format!("{zone}'s mail is released; its Email Routing is left as it is")
                }
                plan::Step::AttachSubdomain {
                    hostname,
                    zone_id,
                    worker,
                    upstream,
                } => {
                    let key = plan::subdomain_key(hostname);
                    directory(
                        cx.env,
                        "setting.put",
                        json!({ "key": key, "value": upstream, "ttl_ms": KEPT_MS }),
                    )
                    .await?;
                    pigeon_core::custom_domain::attach(cx.account, zone_id, hostname, worker)
                        .await?;
                    format!("{hostname} is served by {worker}, from {upstream}")
                }
                _ => continue,
            };
            plan::record(&mut l, step);
            keep_ledger(cx.env, id, &l).await?;
            done.push(outcome);
        }
        Ok(json!({ "instance": id, "done": done }))
    }
}

/// Mint a rule-writer for exactly the reviewed tenant zone. `Scoped::open` on a linked
/// account would return its OAuth bearer without narrowing it.
async fn tenant_mail_token(
    instance: &Instance,
    account: &str,
    link: &str,
    zone: &str,
    zone_id: &str,
    apex: bool,
) -> Result<pigeon_core::tokens::Minted> {
    use pigeon_core::tokens::{self, MintRequest, Policy, Scope};
    let domain = crate::email::domain(instance).ok_or_else(|| bad("No tenant mail domain."))?;
    if !instance.shared_sites
        || !record::dns_name(zone)
        || if apex {
            domain != zone || crate::email::tenant_apex(instance).as_deref() != Some(zone)
        } else {
            !domain.ends_with(&format!(".{zone}"))
                || data_plan::mail_zone(&domain, &instance.zones) != Some(zone)
        }
    {
        return Err(bad(
            "The tenant has not claimed a mail hostname in this zone.",
        ));
    }
    let rows = pigeon_core::cloudflare::call(
        link,
        Method::Get,
        &format!("/zones?account.id={account}&name={zone}"),
        None,
    )
    .await?;
    if tenancy::evidence::exact_zone(account, zone, &rows)? != zone_id {
        return Err(bad("The mail hostname's zone changed; plan again."));
    }
    // A link mints only the permission groups it was granted, each by its own scope: it holds
    // `dns.write` and `zone-settings.write` (`linked::CAPABILITY_SCOPES`), not their Read
    // scopes, so the apex token asks for the Write groups to read the zone's mail records and
    // Email Routing too. It is still one zone's, for five minutes: narrower than the link.
    let permissions: &[&str] = if apex {
        &[
            "Email Routing Rules Write",
            "Zone Read",
            "DNS Write",
            "Zone Settings Write",
        ]
    } else {
        &["Email Routing Rules Write", "Zone Read"]
    };
    let policy = Policy::new(Scope::Zones(vec![zone_id.into()]), permissions);
    let mut request = MintRequest::new(&format!("tenant-mail-{}", instance.id), vec![policy]);
    request.ttl_secs = 300;
    tokens::mint(link, account, &request).await
}

/// Whether `step` is one of the data store's or email's (`data_apply::run` applies it). Its
/// bucket is created as any bucket is.
fn data_step(step: &plan::Step) -> bool {
    use plan::Step as S;
    matches!(
        step,
        S::CreateDatabase { .. }
            | S::Migrate { .. }
            | S::DropLegacyCatalog { .. }
            | S::UploadDataWorker { .. }
            | S::EmptyDataBucket { .. }
            | S::DeleteDataBucket { .. }
            | S::MarkDehydrated { .. }
            | S::WriteEmailConfig { .. }
            | S::CreateQueue { .. }
            | S::ConfigureBackupConsumer { .. }
            | S::QueueBackupInventory { .. }
            | S::StartBrowseBackfill
            | S::AddBucketNotification { .. }
            | S::SetMultipartLifecycle { .. }
            | S::RemovePublisherSlot { .. }
            | S::MintPublisherToken { .. }
            | S::RevokePublisherToken { .. }
            | S::RemoveStaleDns { .. }
            | S::EnableEmailRouting { .. }
            | S::CreateEmailRule { .. }
            | S::SetCatchAll { .. }
            | S::AddDestination { .. }
    )
}

/// Takes plan approval `approval_id` for `caller`, once, if it was approved for `digest`.
async fn take(cx: &Context<'_>, approval_id: &str, digest: &str, caller: &str) -> Result<()> {
    let taken = directory(
        cx.env,
        "approval.take",
        json!({ "id": approval_id, "digest": digest, "caller_id": caller }),
    )
    .await?;
    if let Some(why) = taken["refused"].as_str() {
        return Err(bad(&format!(
            "the plan does not run: {why}. If the account changed since it was approved, \
             plan again."
        )));
    }
    Ok(())
}

impl Capability for Instances {
    fn name(&self) -> &'static str {
        "instances"
    }

    fn routes(&self) -> Vec<&'static str> {
        vec![sites_migration::BROWSER_PATH]
    }

    fn fetch<'a>(&'a self, cx: &'a Context<'a>, req: worker::Request) -> crate::Serve<'a> {
        Box::pin(sites_migration::serve(cx, &self.passkeys.host, req))
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        use pigeon_core::versions::{Component, Kind};
        vec![
            Component::began("instances", Kind::Capability).entry(
                "1.1.0",
                "Records may hold redirects: hostnames in the instance's zones that answer with \
                 an HTTP redirect, attached to the instance's Worker by its plan.",
            ),
            // The site Worker module (`plan::SITE_WORKER`) that instance_apply uploads.
            Component::began("instances.site_worker", Kind::Installed).entry(
                "1.1.0",
                "With redirects, the module answers each redirect host first \
                 (`redirects::MODULE`); without, it is unchanged.",
            ),
        ]
    }

    fn tools(&self) -> Vec<Tool> {
        vec![
            Tool::bare(
                "instances_list",
                "List the platform's instances: each one's account, zones, sites with their \
                 targets and subdomains, Worker, repository and version. Read-only.",
            ),
            Tool {
                name: sites_migration::PLAN,
                description: "Preview copying the approved published Site into unused names in a second linked Cloudflare account. Set propose only to request a passkey-approved stage with no routes.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "source": {"type":"string"},
                        "destination": {"type":"string"},
                        "bucket": {"type":"string"},
                        "worker": {"type":"string"},
                        "propose": {"type":"boolean"}
                    },
                    "required": ["source","destination","bucket","worker"]
                }),
            },
            Tool {
                name: account_move::PLAN,
                description: "Preview moving an instance's record and link to another linked Cloudflare account the owner controls, beside that account's incumbent, adopting a completed Sites stage there. Names what stays in the source for a later cleanup. Set propose only to request the owner's passkey.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": {"type":"string", "description": "The instance to move."},
                        "destination": {"type":"string", "description": "The incumbent instance of the destination account."},
                        "stage": {"type":"string", "description": "The applied site_migration_stage approval."},
                        "propose": {"type":"boolean"}
                    },
                    "required": ["instance","destination","stage"]
                }),
            },
            Tool {
                name: account_move::APPLY,
                description: "Apply a passkey-approved instance account move once. The source account's resources stay in place.",
                input_schema: json!({"type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]}),
            },
            Tool {
                name: zone_move::PLAN,
                description: "For a moved instance: snapshot its zone in the source account (DNS, settings, rulesets, Email Routing, destinations) and answer the ordered zone-move checklist with live status. Name step `copy` or `recreate` to preview that write; set propose to request the owner's passkey for it.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": {"type":"string"},
                        "step": {"type":"string", "enum": [zone_move::COPY, zone_move::RECREATE]},
                        "propose": {"type":"boolean"}
                    },
                    "required": ["instance"]
                }),
            },
            Tool {
                name: zone_move::APPLY,
                description: "Apply one passkey-approved zone-move step once: copy the Data store into the destination and verify it, or recreate the snapshot's DNS records there. Never overwrites.",
                input_schema: json!({"type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]}),
            },
            Tool {
                name: sites_migration::APPLY,
                description: "Apply a passkey-approved Sites account stage once. Source and traffic stay in place.",
                input_schema: json!({"type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]}),
            },
            Tool {
                name: sites_migration::VERIFY,
                description: "Privately verify a staged site path against the approved release. Returns status and file digest, without creating a public route.",
                input_schema: json!({"type":"object","properties":{"plan":{"type":"string"},"path":{"type":"string"}},"required":["plan","path"]}),
            },
            Tool {
                name: manifest::TOOL,
                description: "The console's navigation for one instance, as data: its areas in \
                              order, each with its views, the capability that adds each view \
                              and any upgrade it needs, and how many requests wait in its \
                              Inbox. Computed from the approved record. Read-only.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "instance": { "type": "string", "description": "The instance's id; the home instance when absent." } }
                }),
            },
            Tool {
                name: crate::console::options_read::DRAWER,
                description: "What one capability lets a person set on one instance, resolved \
                              from its declaration and the approved record: each setting with \
                              its value, rules (pattern, maximum, required) and choices; each \
                              credential's state (never a value); each check; what Disable \
                              removes; and the record's problems on its settings. Read it \
                              before `instance_propose` to know which settings exist. Read-only.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": { "type": "string", "description": "The instance's id." },
                        "capability": { "type": "string", "description": "The capability's name, such as `redirects`." }
                    },
                    "required": ["instance", "capability"]
                }),
            },
            Tool {
                name: crate::console::options_read::LIST,
                description: "Every capability of one instance, as the console's Capabilities \
                              list shows it: whether it is on, its summary, what needs \
                              attention, what it needs before it can be enabled, and what \
                              Disable also removes. Read-only.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "instance": { "type": "string", "description": "The instance's id." } },
                    "required": ["instance"]
                }),
            },
            Tool {
                name: "instance_plan",
                description: "Dry run of what an instance needs in its account: its R2 \
                              bucket, its site Worker and the Worker's workers.dev preview, \
                              its custom domains (a redirect host is one, answered by the \
                              Worker's redirect map), \
                              read live and compared with what pigeon made. Changes nothing. \
                              The home instance is read with a short-lived `instance_home` \
                              token (revoked after) and plans only its landing bucket: the \
                              platform's Workers and hosts are kept as they are, never \
                              changed. When there is something to do and nothing in the way, \
                              the plan waits on the console's Approvals tab for the person's \
                              passkey; `instance_apply` then applies exactly that plan, once. \
                              `plan` lists every step as text; `steps` gives each with its \
                              `kind` (change, stop, notice or unchanged), and `unchanged` \
                              counts the steps already in place.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "preview_only": {"type":"boolean","description":"Return the live plan and its fingerprint without creating an approval."},
                        "expected_fingerprint": {"type":"string","description":"Create an approval only if the live plan matches this previously previewed fingerprint."},
                        "data_browse_backfill": {"type":"boolean","description":"With the instance owner's approval, replay retained ingest manifests into the catalog in bounded slices."},
                        "data_catalog_cleanup": {"type":"boolean","description":"After catalog cutover, separately review starting background cleanup of the old derived tables in the main database."},
                        "data_backup_rescan": {"type":"boolean","description":"With the owner's passkey, run the Data backup's inventory again under a new generation: the plan re-uploads the Data Worker binding it, then queues the kickoff. It re-lists every object and copies only what B2 does not already hold. Refused without a backup, its B2 key, or with another consumer on the backup queue. Follow it with data_backup_status."},
                        "release": {"type":"array","items":{"type":"string"},"description":"Host names and zones to give up, in their own plan: a custom domain the instance attached (its custom domain is deleted, so Cloudflare removes its DNS record and certificate) or a mail zone it took (nothing in the account changes; its Email Routing and catch-all stay for whoever takes the zone). Each must be one the instance holds and its record no longer names: change the record first. A shared account's incumbent also gives up its claim on them."},
                        "instance": { "type": "string" }
                    },
                    "required": ["instance"]
                }),
            },
            Tool {
                name: "instance_apply",
                description: "Apply a plan the person approved: reads the account again, \
                              refuses if it no longer gives the same plan, then creates or \
                              uploads each step in order and records it as pigeon's. Never \
                              deletes anything, and never touches what pigeon did not make.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "plan": { "type": "string", "description": "The plan's approval id, from instance_plan." } },
                    "required": ["plan"]
                }),
            },
            Tool {
                name: tenancy::STATUS,
                description: "Review whether an instance was admitted to its shared Sites account.",
                input_schema: json!({"type":"object","properties":{"instance":{"type":"string"}},"required":["instance"]}),
            },
            Tool {
                name: tenancy::zone::TOOL,
                description: "Review whether an admitted Shared Sites tenant may reserve a listed zone. Checks the linked administrator, exact active zone and sibling claims. A separate passkey approval is required to record the reservation.",
                input_schema: json!({"type":"object","properties":{"instance":{"type":"string"},"zone":{"type":"string"}},"required":["instance","zone"]}),
            },
            Tool {
                name: tenancy::conversion::TOOL,
                description: "Dry-run review of converting a dedicated linked account to shared Sites. \
                    The connected administrator must own its exact OAuth link. Reads the existing \
                    ownership ledger, Worker, R2, domains, DNS and Email Routing. The account and \
                    instance change only if the person later approves the exact review with a passkey.",
                input_schema: json!({"type":"object","properties":{"instance":{"type":"string"}},"required":["instance"]}),
            },
            Tool {
                name: tenancy::conversion::REVIEW_TOOL,
                description: "Review saved incumbent changes against owned Cloudflare resources and the shared \
                    Sites inventory. Planning the saved record requires the owner's passkey approval \
                    for this exact re-review.",
                input_schema: json!({"type":"object","properties":{"instance":{"type":"string"}},"required":["instance"]}),
            },
            Tool {
                name: "instance_retire_plan",
                description: "Dry run of retiring a linked instance: lists exactly what would be \
                              removed, only what pigeon's ledger says pigeon made for it (its \
                              platform subdomains and custom domains, its Worker and workers.dev \
                              address, its R2 bucket after emptying it) and pigeon's own state \
                              for it (site users of its hosts with their passkeys and sessions, \
                              publishing queue rows, ledger, link, and last the record), and \
                              what is kept because pigeon did not make it. Removes nothing. \
                              Refuses the home instance; stops when another instance depends on \
                              its Worker or buckets. Otherwise the plan waits on the console's \
                              Approvals tab for the person's passkey; `instance_retire_apply` \
                              then runs exactly that plan. `keep_link` keeps the account link, \
                              to propose and apply the instance again. A Shared Sites tenant \
                              gets its own plan: only what the account inventory reserves to \
                              it and pigeon's receipts say pigeon made, each step with that \
                              proof, then its reservations and admission, its keys, its own \
                              link grant and its record; it stops when a sibling or the \
                              incumbent holds any of it. A converted incumbent is refused. \
                              A Data store's objects are deleted only when a verify run proved \
                              its B2 backup holds them (docs/plans/data-dehydrate.md), or with \
                              `discard_data`; otherwise the plan stops. B2 is never touched.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": { "type": "string" },
                        "keep_link": { "type": "boolean", "description": "Keep the account link (default false: revoke and forget it)." },
                        "discard_data": { "type": "boolean", "description": "Delete the Data store's objects even with no verified B2 copy (default false: the plan stops)." }
                    },
                    "required": ["instance"]
                }),
            },
            Tool {
                name: "instance_retire_apply",
                description: "Run a retire plan the person approved: reads everything again and \
                              refuses if it no longer gives the same plan, then stops serving \
                              (subdomains, custom domains, workers.dev), deletes the Worker, \
                              empties and deletes the bucket, removes pigeon's state for the \
                              instance and last its record, recording each step. If a step \
                              fails, call it again with the same plan to resume from that step.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "plan": { "type": "string", "description": "The retire plan's approval id, from instance_retire_plan." } },
                    "required": ["plan"]
                }),
            },
            Tool {
                name: rename::TOOL,
                description: "R1: rename the home instance's id from `pigeon-security/platform` \
                              to `pigeon.dev`, its zone. Without `plan`, the dry run: lists \
                              exactly what it would do (write instance:pigeon.dev, move the \
                              ledger and any GitHub state, expire open approvals naming the old \
                              id, swap the index entry, re-attribute CI jobs, leave a tombstone \
                              at the old key answering the old id for 30 days) and, unless \
                              `dry_run`, waits on the console's Approvals tab for the person's \
                              passkey, bound to both ids, the home record's digest and the \
                              steps. With `plan` (that approval), reads everything again, \
                              refuses if the record or the plan changed, and runs it once. \
                              Refuses when pigeon.dev already exists as a different record. A \
                              second run finds nothing to do.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "dry_run": { "type": "boolean", "description": "Only list the steps; ask for no approval." },
                        "plan": { "type": "string", "description": "The rename plan's approval id, to run it." }
                    }
                }),
            },
        ]
        .into_iter()
        .chain(crate::data_dehydrate::tools())
        .chain(crate::data_export::tools())
        .chain([
            Tool::bare(
                "instance_subdomains",
                "The platform subdomains approved plans attached, each with the instance \
                 Worker's address it is served from: what pigeon-sites serves by host. Read-only.",
            ),
            Tool {
                name: "instance_propose",
                description: "Propose a new or changed instance record (the whole record, with \
                              the `version` it was edited from). It is checked as the console \
                              checks it and waits on the console's Approvals tab; it changes \
                              nothing until the person approves it with their passkey. Answers \
                              the approval's id and the changes, or the problems.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "record": { "type": "object", "additionalProperties": true } },
                    "required": ["record"]
                }),
            },
        ])
        .collect()
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(async move {
            match tool {
                "instances_list" => Ok(to_value(listed(cx).await?)),
                manifest::TOOL => manifest::console_manifest(cx, args).await,
                crate::console::options_read::DRAWER => {
                    crate::console::options_read::capability_options(cx, args, &self.passkeys.host)
                        .await
                }
                crate::console::options_read::LIST => {
                    crate::console::options_read::capabilities_options(
                        cx,
                        args,
                        &self.passkeys.host,
                    )
                    .await
                }
                "instance_propose" => self.propose(cx, args).await,
                "instance_plan" => self.plan(cx, args).await,
                sites_migration::PLAN => {
                    sites_migration::plan(cx, &self.passkeys.host, &self.zone, args).await
                }
                sites_migration::APPLY => {
                    sites_migration::apply(cx, &self.passkeys.host, &self.zone, args).await
                }
                sites_migration::VERIFY => {
                    sites_migration::verify(cx, &self.passkeys.host, args).await
                }
                account_move::PLAN => account_move::plan(cx, &self.passkeys.host, args).await,
                account_move::APPLY => account_move::apply(cx, &self.passkeys.host, args).await,
                zone_move::PLAN => zone_move::plan(cx, &self.passkeys.host, args).await,
                zone_move::APPLY => zone_move::apply(cx, &self.passkeys.host, args).await,
                tenancy::conversion::TOOL => {
                    tenancy::conversion::status(cx, &self.passkeys.host, arg(args, "instance")?)
                        .await
                }
                tenancy::conversion::REVIEW_TOOL => {
                    tenancy::conversion::review_status(
                        cx,
                        &self.passkeys.host,
                        arg(args, "instance")?,
                    )
                    .await
                }
                tenancy::zone::TOOL => {
                    tenancy::zone::status(
                        cx,
                        &self.passkeys.host,
                        arg(args, "instance")?,
                        arg(args, "zone")?,
                    )
                    .await
                }
                tenancy::STATUS => tenancy::status(cx.env, arg(args, "instance")?).await,
                "instance_subdomains" => subdomains(cx.env, &self.zone).await,
                "instance_apply" => self.apply(cx, args).await,
                "instance_retire_plan" => self.retire_plan(cx, args).await,
                "instance_retire_apply" => self.retire_apply(cx, args).await,
                crate::data_dehydrate::VERIFY => crate::data_dehydrate::verify(cx, args).await,
                crate::data_dehydrate::STATUS => crate::data_dehydrate::status(cx, args).await,
                crate::data_export::START => crate::data_export::start(cx, args).await,
                crate::data_export::STATUS => crate::data_export::status(cx, args).await,
                rename::TOOL => self.rename_home(cx, args).await,
                other => Err(unknown(other)),
            }
        })
    }

    fn write_check<'a>(
        &'a self,
        cx: &'a Context<'a>,
        w: &'a crate::console::write::Write<'a>,
    ) -> Call<'a> {
        Box::pin(async move {
            if w.action.id == tenancy::zone::ACTION {
                return tenancy::zone::write(cx, &self.passkeys.host, w, false).await;
            }
            if w.action.id == tenancy::conversion::ACTION {
                return tenancy::conversion::write(cx, &self.passkeys.host, w, false).await;
            }
            if w.action.id == tenancy::conversion::REVIEW_ACTION {
                return tenancy::conversion::write_review(cx, &self.passkeys.host, w, false).await;
            }
            if w.action.id == tenancy::ADMIT {
                return tenancy::review(cx, &self.passkeys.host, w).await;
            }
            let text = w.change["record"].as_str().unwrap_or_default();
            self.put_check(
                cx,
                w.text(),
                text,
                w.change["jobs_audit"].as_str(),
                w.person,
            )
            .await
        })
    }

    fn write_make<'a>(
        &'a self,
        cx: &'a Context<'a>,
        w: &'a crate::console::write::Write<'a>,
    ) -> Call<'a> {
        Box::pin(async move {
            if w.action.id == tenancy::zone::ACTION {
                return tenancy::zone::write(cx, &self.passkeys.host, w, true).await;
            }
            if w.action.id == tenancy::conversion::ACTION {
                return tenancy::conversion::write(cx, &self.passkeys.host, w, true).await;
            }
            if w.action.id == tenancy::conversion::REVIEW_ACTION {
                return tenancy::conversion::write_review(cx, &self.passkeys.host, w, true).await;
            }
            if w.action.id == tenancy::ADMIT {
                tenancy::review(cx, &self.passkeys.host, w).await?;
                tenancy::success(
                    directory(
                        cx.env,
                        "cf.tenancy.admit",
                        json!({
                            "target": w.target, "person": w.person.id,
                        }),
                    )
                    .await?,
                )?;
                return Ok(json!({"message":"Shared Sites tenant admitted."}));
            }
            let person = w.person;
            let text = w.change["record"].as_str().unwrap_or_default();
            self.put_record(cx, w.text(), text, person, w.change["jobs_audit"].as_str())
                .await
        })
    }
}
