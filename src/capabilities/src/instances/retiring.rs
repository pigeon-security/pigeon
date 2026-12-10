//! `instance_retire_plan` and `instance_retire_apply`: the reads and writes around the pure
//! [`super::retire`] plan. The plan waits for the person's passkey as a linked plan does, bound
//! to its digest; applying it runs each step in order and keeps a journal, so a run that stopped
//! resumes where it stopped.

use pigeon_core::{Account, custom_domain, r2, workers};
use serde_json::{Value, json};

use super::retire::{self, Journal, SeenBucket, SeenWorker, SiteUser, Step};
use super::tenancy::retiring as tenant;
use super::{Instances, bad, keep_ledger, ledger, one, record};
use crate::users::{User, directory};
use crate::{Context, arg};

/// The approval kind a retire plan waits under: the linked plan's, marked as a retire.
const KIND: pigeon_core::approval::Kind = pigeon_core::approval::Kind::LinkedPlan;

/// How long a retire journal is kept: long enough to resume, then forgotten.
const JOURNAL_KEPT_MS: i64 = 30 * 24 * 3_600_000;

/// Whether approval `got` (as `approval.get` answers it) is a retire plan.
pub fn is_retire(got: &Value) -> bool {
    got["kind"] == KIND.name() && got["payload"]["retire"] == true
}

async fn setting(env: &worker::Env, key: &str) -> worker::Result<Option<String>> {
    Ok(
        match directory(env, "setting.get", json!({ "key": key })).await? {
            Value::String(s) if !s.is_empty() => Some(s),
            _ => None,
        },
    )
}

async fn forget(env: &worker::Env, key: &str) -> worker::Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": key, "value": "", "ttl_ms": 1 }),
    )
    .await?;
    Ok(())
}

impl Instances {
    /// The linked account to read, if the instance has a link: refreshed, and checked against
    /// the account its record names.
    async fn retire_account(
        &self,
        cx: &Context<'_>,
        instance: &record::Instance,
    ) -> worker::Result<Option<Account>> {
        let record::AccountRef::Linked {
            account_id: Some(wanted),
        } = &instance.account
        else {
            return Ok(None);
        };
        if crate::linked::link(cx.env, &instance.id).await?.is_none() {
            return Ok(None);
        }
        let account = crate::linked::account_for(cx.env, &self.passkeys.host, &instance.id).await?;
        if &account.id != wanted {
            return Err(bad(&format!(
                "instance {} is linked to account {}, but its record names {wanted}",
                instance.id, account.id
            )));
        }
        Ok(Some(account))
    }

    /// What is there for `instance` now. Reads only.
    async fn retire_seen(
        &self,
        cx: &Context<'_>,
        instance: &record::Instance,
        ledger: &super::plan::Ledger,
        account: Option<&Account>,
    ) -> worker::Result<(retire::Seen, retire::SeenData)> {
        let env = cx.env;
        let mut seen = retire::Seen {
            account_id: account.map(|a| a.id.clone()),
            ..Default::default()
        };
        let mut data = retire::SeenData::default();
        if let Some(account) = account {
            let mut names: Vec<String> = ledger.workers.iter().map(|(n, _)| n.clone()).collect();
            names.extend(instance.worker.clone());
            names.sort();
            names.dedup();
            let token = account.bearer.as_deref().unwrap_or_default();
            for name in names {
                let exists = workers::exists(account, &name).await?;
                let workers_dev = if exists {
                    let path = format!("/accounts/{}/workers/scripts/{name}/subdomain", account.id);
                    let sub =
                        pigeon_core::cloudflare::call(token, worker::Method::Get, &path, None)
                            .await?;
                    Some(sub["enabled"].as_bool() == Some(true))
                } else {
                    None
                };
                seen.workers.push(SeenWorker {
                    name,
                    exists,
                    workers_dev,
                });
            }
            let mut buckets: Vec<String> = ledger.buckets.clone();
            buckets.extend(instance.sites.iter().map(|s| s.bucket.clone()));
            buckets.sort();
            buckets.dedup();
            for name in buckets {
                let jurisdiction = instance
                    .sites
                    .iter()
                    .find(|s| s.bucket == name)
                    .or(instance.sites.first())
                    .and_then(|s| s.jurisdiction.clone());
                let b = r2::Bucket {
                    name: name.clone(),
                    jurisdiction: jurisdiction.clone(),
                };
                let exists = r2::bucket_exists(account, &b).await?;
                // Only pigeon's own bucket is listed.
                let (objects, more) = if exists && ledger.buckets.contains(&name) {
                    count(instance, account, &b).await?
                } else {
                    (0, false)
                };
                seen.buckets.push(SeenBucket {
                    name,
                    jurisdiction,
                    exists,
                    objects,
                    more,
                });
            }
            data = retire_data(token, &account.id, instance, &seen.buckets).await?;
            // Each Domain target and each redirect host: both are custom domains of the Worker.
            let mut domain_hosts: Vec<String> = instance
                .sites
                .iter()
                .flat_map(|s| s.targets.iter())
                .filter_map(|t| match t {
                    record::Target::Domain { hostname }
                    | record::Target::PathMount { hostname, .. } => Some(hostname.clone()),
                    _ => None,
                })
                .chain(
                    instance
                        .redirects
                        .iter()
                        .map(|r| r.host.to_ascii_lowercase()),
                )
                .collect();
            domain_hosts.sort();
            domain_hosts.dedup();
            for hostname in &domain_hosts {
                let service = workers::custom_domains(account, hostname)
                    .await?
                    .iter()
                    .find(|d| d["hostname"].as_str() == Some(hostname.as_str()))
                    .and_then(|d| d["service"].as_str())
                    .map(str::to_string);
                seen.domains.push(super::plan::SeenDomain {
                    hostname: hostname.clone(),
                    zone_id: None,
                    service,
                });
            }
        }
        seen.subdomains = self.observe_subdomains(cx, instance).await?;
        let hosts = retire::hosts(instance, &self.zone);
        let listed = directory(env, "users.list", json!({})).await?;
        let users: Vec<User> = serde_json::from_value(listed["users"].clone())?;
        for u in users {
            if let Some(host) = u
                .kind
                .strip_prefix("site:")
                .filter(|h| hosts.iter().any(|x| x == h))
            {
                seen.site_users.push(SiteUser {
                    id: u.id.clone(),
                    host: host.to_string(),
                });
            }
        }
        for key in retire::state_keys(&instance.id) {
            if setting(env, &key).await?.is_some() {
                seen.settings.push(key);
            }
        }
        seen.linked = crate::linked::link(env, &instance.id).await?.is_some();
        Ok((seen, data))
    }

    /// The retire plan for instance `id` as things are now, with its digest.
    async fn retire_planned(
        &self,
        cx: &Context<'_>,
        id: &str,
        keep_link: bool,
        discard_data: bool,
    ) -> worker::Result<(record::Instance, Option<String>, Vec<Step>, String)> {
        let instance = one(cx.env, id)
            .await?
            .ok_or_else(|| bad(&format!("there is no instance {id}")))?;
        if instance.shared_sites {
            return Err(bad(
                "A Shared Sites tenant is retired by its own plan; plan it again.",
            ));
        }
        if let Some(account) = super::tenancy::linked_id(&instance)
            && let Some(group) = super::tenancy::group(cx.env, account).await?
            && let Some(why) = tenant::refusal(&instance, Some(&group))
        {
            return Err(bad(&why));
        }
        if let Some(why) = retire::refusal(&instance) {
            return Err(bad(&why));
        }
        let l = ledger(cx.env, id).await?;
        let account = self.retire_account(cx, &instance).await?;
        let (seen, data) = self
            .retire_seen(cx, &instance, &l, account.as_ref())
            .await?;
        let others: Vec<record::Instance> = super::all(cx.env)
            .await?
            .into_iter()
            .filter(|o| o.id != id)
            .collect();
        let steps = retire::plan_with(
            &instance,
            &seen,
            &l,
            &others,
            keep_link,
            &data,
            discard_data,
        );
        let digest = retire::digest(&instance, seen.account_id.as_deref(), &steps);
        Ok((instance, seen.account_id, steps, digest))
    }

    /// `instance_retire_plan`: the dry run, and an approval when nothing is in the way.
    pub(super) async fn retire_plan(
        &self,
        cx: &Context<'_>,
        args: &Value,
    ) -> worker::Result<Value> {
        let caller = cx
            .caller
            .ok_or_else(|| bad("planning needs a known caller"))?;
        let person = caller
            .acting_for
            .as_ref()
            .ok_or_else(|| bad("the caller acts for no person who could approve this"))?;
        let id = arg(args, "instance")?;
        let keep_link = args["keep_link"].as_bool().unwrap_or(false);
        let discard_data = args["discard_data"].as_bool().unwrap_or(false);
        if one(cx.env, id).await?.is_some_and(|i| i.shared_sites) {
            return self
                .tenant_retire_plan(cx, &caller.user.id, &person.id, id, keep_link, discard_data)
                .await;
        }
        let (instance, account_id, steps, digest) =
            self.retire_planned(cx, id, keep_link, discard_data).await?;
        let lines = retire::describe(&steps);
        if steps.iter().any(Step::stops) {
            return Ok(json!({ "instance": id, "plan": lines, "applies": false,
                "note": "Something is in the way; nothing was asked or removed." }));
        }
        let made = directory(
            cx.env,
            "approval.create",
            json!({
                "kind": KIND.name(),
                "subject": id,
                "digest": digest,
                "summary": { "retire": true, "instance": id, "account_id": account_id,
                             "version": instance.version, "plan": lines },
                "payload": { "retire": true, "keep_link": keep_link,
                             "discard_data": discard_data, "steps": steps },
                "caller_id": caller.user.id,
                "approver_id": person.id,
            }),
        )
        .await?;
        Ok(json!({
            "instance": id,
            "plan": lines,
            "applies": true,
            "approval": made["record"]["id"],
            "waits_until_ms": made["record"]["expires_ms"],
            "note": "Nothing is removed until the person approves this plan on the console's \
                     Approvals tab; then the platform runs it once, as you \
                     (instance_retire_apply). If it stops part way, instance_retire_apply \
                     {plan: <this approval>} resumes it.",
        }))
    }

    /// `instance_retire_apply`: the approved retire plan, if things still give the same plan;
    /// or the rest of a run that stopped.
    pub(super) async fn retire_apply(
        &self,
        cx: &Context<'_>,
        args: &Value,
    ) -> worker::Result<Value> {
        let caller = cx
            .caller
            .ok_or_else(|| bad("applying needs a known caller"))?;
        let approval_id = arg(args, "plan")?;
        let jkey = retire::journal_key(approval_id);
        let saved = setting(cx.env, &jkey).await?;
        if let Some(text) = saved.as_deref()
            && tenant::Journal::is_tenant(text)
        {
            let journal: tenant::Journal = serde_json::from_str(text)?;
            return self.tenant_run(cx, &caller.user.id, &jkey, journal).await;
        }
        let mut journal: Journal = match saved {
            Some(text) => serde_json::from_str(&text)?,
            None => {
                let got = directory(cx.env, "approval.get", json!({ "id": approval_id })).await?;
                if is_retire(&got) && got["payload"]["tenant"] == true {
                    return self
                        .tenant_start(cx, &caller.user.id, approval_id, &jkey, &got)
                        .await;
                }
                let id = got["subject"]
                    .as_str()
                    .filter(|_| is_retire(&got))
                    .ok_or_else(|| bad(&format!("there is no retire plan approval {approval_id}")))?
                    .to_string();
                let keep_link = got["payload"]["keep_link"].as_bool().unwrap_or(false);
                let discard_data = got["payload"]["discard_data"].as_bool().unwrap_or(false);
                let (_, account_id, steps, digest) = self
                    .retire_planned(cx, &id, keep_link, discard_data)
                    .await?;
                let taken = directory(
                    cx.env,
                    "approval.take",
                    json!({ "id": approval_id, "digest": digest, "caller_id": caller.user.id }),
                )
                .await?;
                if let Some(why) = taken["refused"].as_str() {
                    return Err(bad(&format!(
                        "the retire plan does not run: {why}. If anything changed since it was \
                         approved, plan again."
                    )));
                }
                let j = Journal::new(&id, account_id.as_deref(), &caller.user.id, &steps);
                keep_journal(cx.env, &jkey, &j).await?;
                j
            }
        };
        if journal.caller_id != caller.user.id {
            return Err(bad("only the caller the plan was approved for may run it"));
        }
        let account = if journal.needs_account() {
            let a =
                crate::linked::account_for(cx.env, &self.passkeys.host, &journal.instance).await?;
            if journal.account_id.as_deref() != Some(a.id.as_str()) {
                return Err(bad(&format!(
                    "instance {} is now linked to account {}, not the one the plan read",
                    journal.instance, a.id
                )));
            }
            Some(a)
        } else {
            None
        };
        let journal_account = journal
            .account_id
            .clone()
            .filter(|_| journal.next().is_some());
        let instance = journal.instance.clone();
        let remaining = async {
            let mut done = Vec::new();
            while let Some(i) = journal.next() {
                let step = journal.steps[i].clone();
                match self
                    .retire_step(cx, &journal.instance, account.as_ref(), &step)
                    .await
                {
                    Ok(outcome) => {
                        journal.finish(i);
                        keep_journal(cx.env, &jkey, &journal).await?;
                        done.push(outcome);
                    }
                    Err(e) => {
                        journal.fail(i, &e.to_string());
                        keep_journal(cx.env, &jkey, &journal).await?;
                        return Ok(json!({
                            "instance": journal.instance, "done": done, "complete": false,
                            "failed": journal.failed,
                            "note": "Nothing after the failed step was tried. Call \
                                     instance_retire_apply again with the same plan to resume.",
                        }));
                    }
                }
            }
            Ok(json!({
                "instance": journal.instance, "done": done, "complete": true,
                "note": if done.is_empty() { "This retire plan had already run." } else { "Retired." },
            }))
        };
        if let Some(linked) = journal_account.as_deref() {
            super::tenancy::conversion::dedicated_write(cx.env, &instance, linked, None, remaining)
                .await
        } else {
            remaining.await
        }
    }

    /// Runs one step; each is safe to run again.
    async fn retire_step(
        &self,
        cx: &Context<'_>,
        id: &str,
        account: Option<&Account>,
        step: &Step,
    ) -> worker::Result<String> {
        let env = cx.env;
        let linked = || account.ok_or_else(|| bad("the linked account is not at hand"));
        let outcome = match step {
            Step::Keep { .. } | Step::Blocked { .. } => return Ok(String::new()),
            Step::DetachSubdomain { hostname, worker } => {
                let detached = match worker {
                    Some(w) => custom_domain::detach(cx.account, hostname, w).await?,
                    None => false,
                };
                forget(env, &retire::upstream_key(hostname)).await?;
                if detached {
                    format!("{hostname} is no longer served")
                } else {
                    format!("forgot {hostname}'s upstream")
                }
            }
            Step::DetachDomain { hostname, worker } => {
                custom_domain::detach(linked()?, hostname, worker).await?;
                format!("{hostname} is no longer served by {worker}")
            }
            Step::DisableWorkersDev { name } => {
                workers::disable_workers_dev(linked()?, name).await?;
                format!("{name}'s workers.dev address is off")
            }
            Step::DeleteWorker { name } => {
                let a = linked()?;
                // Cloudflare refuses to delete a queue's consumer: take it off its queues first.
                let freed = free_queue_consumers(a, name).await?;
                let deleted = match workers::delete(a, name).await {
                    Ok(_) => true,
                    // Cloudflare can keep refusing a name whose Worker is gone (a stale
                    // consumer record): a Worker that is not there is deleted.
                    Err(e) => {
                        if workers::exists(a, name).await? {
                            return Err(e);
                        }
                        false
                    }
                };
                let freed = if freed == 0 {
                    String::new()
                } else {
                    format!(", after taking it off {freed} queue consumer(s)")
                };
                if deleted {
                    format!("deleted Worker {name}{freed}")
                } else {
                    format!("Worker {name} was already gone{freed}")
                }
            }
            Step::EmptyBucket {
                name, jurisdiction, ..
            } => {
                let b = r2::Bucket {
                    name: name.clone(),
                    jurisdiction: jurisdiction.clone(),
                };
                match r2::empty_or_expire(linked()?, &b).await? {
                    r2::Emptied::Deleted(n) => format!("deleted {n} objects in bucket {name}"),
                    r2::Emptied::Expiring { listed } => {
                        return Err(bad(&format!(
                            "R2 bucket {name} still holds more than {listed} objects, too many \
                             to delete in one call: lifecycle rule {} now deletes every object \
                             (Cloudflare usually runs it within a day). Call \
                             instance_retire_apply again with the same plan once the bucket is \
                             empty; it resumes here",
                            r2::RETIRE_EXPIRY_RULE
                        )));
                    }
                }
            }
            Step::DeleteBucket { name, jurisdiction } => {
                let b = r2::Bucket {
                    name: name.clone(),
                    jurisdiction: jurisdiction.clone(),
                };
                r2::delete_bucket(linked()?, &b).await?;
                format!("deleted bucket {name}")
            }
            Step::RemoveSiteUser { id: user, host } => {
                let got: Option<User> = serde_json::from_value(
                    directory(env, "users.get", json!({ "id": user })).await?,
                )?;
                if got.is_some_and(|u| u.kind == format!("site:{host}")) {
                    directory(env, "users.remove", json!({ "id": user })).await?;
                }
                format!("removed site user {user} of {host}")
            }
            Step::Forget { key } => {
                forget(env, key).await?;
                format!("forgot {key}")
            }
            Step::Unlink => crate::linked::forget(env, &self.passkeys.host, id).await?,
            Step::ForgetLink { .. } => crate::linked::forget_link_only(env, id).await?,
            Step::RemoveRecord { id } => {
                let mut index = super::ids(env).await?;
                if index.contains(id) {
                    index.retain(|i| i != id);
                    super::put(env, super::INDEX, &serde_json::to_string(&index)?).await?;
                }
                forget(env, &super::key(id)).await?;
                // Its members go with it, so a later instance of the same id starts with none.
                crate::users::directory(
                    env,
                    "members.forget",
                    serde_json::json!({ "instance": id }),
                )
                .await?;
                format!("instance {id} is retired")
            }
        };
        // What a step removed is no longer pigeon's: keep the ledger true until it is forgotten.
        if matches!(
            step,
            Step::DeleteWorker { .. }
                | Step::DeleteBucket { .. }
                | Step::DetachDomain { .. }
                | Step::DetachSubdomain { .. }
        ) && setting(env, &super::plan::ledger_key(id)).await?.is_some()
        {
            let mut l = ledger(env, id).await?;
            retire::unrecord(&mut l, step);
            keep_ledger(env, id, &l).await?;
        }
        Ok(outcome)
    }
}

async fn keep_journal(env: &worker::Env, key: &str, j: &Journal) -> worker::Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": key, "value": serde_json::to_string(j)?, "ttl_ms": JOURNAL_KEPT_MS }),
    )
    .await?;
    Ok(())
}

// ---- a Shared Sites tenant (docs/plans/shared-sites-accounts.md, "Retiring a tenant") ----

/// A Cloudflare DELETE that counts a thing already gone as done.
/// Removes Worker `script` from the consumers of every queue in the account, so it can be
/// deleted; answers how many it removed. An account whose queues the link cannot list (a link
/// without the Queues scope, which then made none) has none to remove.
async fn free_queue_consumers(account: &Account, script: &str) -> worker::Result<usize> {
    let token = account.bearer.as_deref().unwrap_or_default();
    let mut removed = 0;
    let mut page = 1;
    loop {
        let path = format!("/accounts/{}/queues?per_page=100&page={page}", account.id);
        let queues =
            match pigeon_core::cloudflare::call(token, worker::Method::Get, &path, None).await {
                Ok(q) => q,
                Err(e) if page == 1 && e.to_string().contains(": 403:") => return Ok(0),
                Err(e) => return Err(e),
            };
        let listed = queues.as_array().map_or(0, Vec::len);
        for id in queues
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| q["queue_id"].as_str())
        {
            let base = format!("/accounts/{}/queues/{id}/consumers", account.id);
            let consumers =
                pigeon_core::cloudflare::call(token, worker::Method::Get, &base, None).await?;
            for consumer in retire::consumers_of(&consumers, script) {
                delete_gone(token, &format!("{base}/{consumer}")).await?;
                removed += 1;
            }
        }
        if listed < 100 {
            return Ok(removed);
        }
        page += 1;
    }
}

async fn delete_gone(token: &str, path: &str) -> worker::Result<bool> {
    match pigeon_core::cloudflare::call(token, worker::Method::Delete, path, None).await {
        Ok(_) => Ok(true),
        Err(e) if e.to_string().contains(": 404:") => Ok(false),
        Err(e) => Err(e),
    }
}

impl Instances {
    /// What is there for tenant `instance` now. Reads only; reads the provider (through the
    /// tenant's own link, refreshed) only when its inventory names a provider resource.
    async fn tenant_seen(
        &self,
        cx: &Context<'_>,
        instance: &record::Instance,
        group: Option<&super::tenancy::Group>,
        ledger: &super::plan::Ledger,
        others: &[record::Instance],
    ) -> worker::Result<(tenant::Seen, retire::SeenData)> {
        use super::tenancy::Kind;
        let env = cx.env;
        let id = instance.id.as_str();
        let mut seen = tenant::Seen::default();
        let mut data = retire::SeenData::default();
        let link = crate::linked::link(env, id).await?;
        seen.linked = link.is_some();
        seen.linked_by_id = link.and_then(|l| l.linked_by_id);
        let account_id = super::tenancy::linked_id(instance);
        if let Some(account) = account_id {
            for o in others
                .iter()
                .filter(|o| super::tenancy::linked_id(o) == Some(account))
            {
                if let Some(l) = crate::linked::link(env, &o.id).await?
                    && l.account_id == account
                {
                    seen.sibling_links.push(tenant::SiblingLink {
                        instance: o.id.clone(),
                        linked_by_id: l.linked_by_id,
                    });
                }
            }
        }
        let inventory = tenant::inventory(id, group, ledger);
        if seen.linked
            && !inventory.is_empty()
            && let Some(account) = account_id
        {
            let acc =
                crate::linked::account_for_bound(env, &self.passkeys.host, id, account).await?;
            seen.provider_read = true;
            let token = acc.bearer.clone().unwrap_or_default();
            let mut queues: Option<Vec<Value>> = None;
            let mut apps: Option<Value> = None;
            let mut secrets: Option<Vec<Value>> = None;
            for r in &inventory {
                let name = r.id.as_str();
                match r.kind {
                    Kind::Worker => {
                        let exists = workers::exists(&acc, name).await?;
                        let workers_dev = if exists {
                            let path =
                                format!("/accounts/{account}/workers/scripts/{name}/subdomain");
                            let sub = pigeon_core::cloudflare::call(
                                &token,
                                worker::Method::Get,
                                &path,
                                None,
                            )
                            .await?;
                            Some(sub["enabled"].as_bool() == Some(true))
                        } else {
                            None
                        };
                        seen.workers.push(SeenWorker {
                            name: name.into(),
                            exists,
                            workers_dev,
                        });
                    }
                    Kind::Bucket => {
                        let jurisdiction = instance
                            .sites
                            .iter()
                            .find(|s| s.bucket == name)
                            .and_then(|s| s.jurisdiction.clone());
                        let b = r2::Bucket {
                            name: name.into(),
                            jurisdiction: jurisdiction.clone(),
                        };
                        let exists = r2::bucket_exists(&acc, &b).await?;
                        // Only a bucket pigeon holds a receipt for is listed.
                        let receipted = ledger.buckets.iter().any(|x| x == name)
                            || ledger.jobs_audit_buckets.iter().any(|x| x == name);
                        let (objects, more) = if exists && receipted {
                            count(instance, &acc, &b).await?
                        } else {
                            (0, false)
                        };
                        seen.buckets.push(SeenBucket {
                            name: name.into(),
                            jurisdiction,
                            exists,
                            objects,
                            more,
                        });
                    }
                    Kind::Database => {
                        let rows = super::tenancy::evidence::listed(
                            &token,
                            &format!("/accounts/{account}/d1/database?name={name}"),
                        )
                        .await?;
                        if let Some(row) = rows.iter().find(|row| row["name"] == name) {
                            seen.databases.push(tenant::SeenNamed {
                                name: name.into(),
                                id: row["uuid"].as_str().map(str::to_string),
                            });
                        }
                    }
                    Kind::Queue => {
                        if queues.is_none() {
                            queues = Some(
                                super::tenancy::evidence::listed(
                                    &token,
                                    &format!("/accounts/{account}/queues"),
                                )
                                .await?,
                            );
                        }
                        if let Some(row) = queues
                            .iter()
                            .flatten()
                            .find(|row| row["queue_name"] == name)
                        {
                            seen.queues.push(tenant::SeenNamed {
                                name: name.into(),
                                id: row["queue_id"].as_str().map(str::to_string),
                            });
                        }
                    }
                    Kind::ContainerApp => {
                        if apps.is_none() {
                            apps = Some(
                                pigeon_core::cloudflare::call(
                                    &token,
                                    worker::Method::Get,
                                    &format!("/accounts/{account}/containers/applications"),
                                    None,
                                )
                                .await?,
                            );
                        }
                        if let Some(row) = apps
                            .as_ref()
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .find(|row| row["name"] == name)
                        {
                            seen.apps.push(tenant::SeenNamed {
                                name: name.into(),
                                id: row["id"].as_str().map(str::to_string),
                            });
                        }
                    }
                    Kind::Domain => {
                        let found = workers::custom_domains(&acc, name).await?;
                        if let Some(d) = found.iter().find(|d| d["hostname"].as_str() == Some(name))
                        {
                            seen.domains.push(tenant::SeenAttachment {
                                hostname: name.into(),
                                service: d["service"].as_str().map(str::to_string),
                                provider_id: d["id"].as_str().map(str::to_string),
                            });
                        }
                    }
                    Kind::Secret | Kind::SecretPrefix => {
                        let Some(store) = group.and_then(|g| g.store_id()) else {
                            continue;
                        };
                        if secrets.is_none() {
                            secrets = Some(
                                super::tenancy::evidence::listed(
                                    &token,
                                    &format!(
                                        "/accounts/{account}/secrets_store/stores/{store}/secrets"
                                    ),
                                )
                                .await?,
                            );
                        }
                        for row in secrets.iter().flatten() {
                            let Some(slot) = row["name"].as_str() else {
                                continue;
                            };
                            let named = match r.kind {
                                Kind::Secret => slot == name,
                                _ => super::tenancy::covers(r, slot),
                            };
                            if named && !seen.secrets.iter().any(|s| s.name == slot) {
                                seen.secrets.push(tenant::SeenNamed {
                                    name: slot.into(),
                                    id: row["id"].as_str().map(str::to_string),
                                });
                            }
                        }
                    }
                    Kind::Token | Kind::SecretsStore => {}
                }
            }
            data = retire_data(&token, account, instance, &seen.buckets).await?;
        }
        // Its site users, as the dedicated path finds them.
        let hosts = retire::hosts(instance, &self.zone);
        if !hosts.is_empty() {
            let listed = directory(env, "users.list", json!({})).await?;
            let users: Vec<User> = serde_json::from_value(listed["users"].clone())?;
            for u in users {
                if let Some(host) = u
                    .kind
                    .strip_prefix("site:")
                    .filter(|h| hosts.iter().any(|x| x == h))
                {
                    seen.site_users.push(SiteUser {
                        id: u.id.clone(),
                        host: host.to_string(),
                    });
                }
            }
        }
        // Work that has not finished.
        for run in crate::ingest::unfinished(env, id).await? {
            seen.unfinished
                .push(format!("ingest run {run} for {id} is not finished"));
        }
        if let Some(text) = setting(env, &crate::github::deploy_key(id)).await?
            && let Ok(row) = serde_json::from_str::<Value>(&text)
            && matches!(row["state"].as_str(), Some("pending" | "running"))
        {
            seen.unfinished
                .push(format!("a publishing job for {id} is not finished"));
        }
        Ok((seen, data))
    }

    /// The tenant retire plan for `id` as things are now: the record, the account read, the
    /// inventory revision, the steps and their digest.
    #[allow(clippy::type_complexity)]
    async fn tenant_planned(
        &self,
        cx: &Context<'_>,
        id: &str,
        keep_link: bool,
        discard_data: bool,
    ) -> worker::Result<(
        record::Instance,
        Option<String>,
        Option<u64>,
        Vec<tenant::Step>,
        String,
    )> {
        let instance = one(cx.env, id)
            .await?
            .ok_or_else(|| bad(&format!("there is no instance {id}")))?;
        let account_id = super::tenancy::linked_id(&instance).map(str::to_string);
        let group = match account_id.as_deref() {
            Some(account) => super::tenancy::group(cx.env, account).await?,
            None => None,
        };
        if let Some(why) = tenant::refusal(&instance, group.as_ref()) {
            return Err(bad(&why));
        }
        let l = ledger(cx.env, id).await?;
        let others: Vec<record::Instance> = super::all(cx.env)
            .await?
            .into_iter()
            .filter(|o| o.id != id)
            .collect();
        let (seen, data) = self
            .tenant_seen(cx, &instance, group.as_ref(), &l, &others)
            .await?;
        let steps = tenant::plan_with(
            &instance,
            group.as_ref(),
            &l,
            &seen,
            &others,
            keep_link,
            &data,
            discard_data,
        );
        let revision = group.as_ref().map(|g| g.revision);
        let digest = tenant::digest(&instance, account_id.as_deref(), revision, &steps);
        Ok((instance, account_id, revision, steps, digest))
    }

    /// `instance_retire_plan` for a Shared Sites tenant.
    async fn tenant_retire_plan(
        &self,
        cx: &Context<'_>,
        caller_id: &str,
        approver_id: &str,
        id: &str,
        keep_link: bool,
        discard_data: bool,
    ) -> worker::Result<Value> {
        let (instance, account_id, revision, steps, digest) =
            self.tenant_planned(cx, id, keep_link, discard_data).await?;
        let lines = tenant::describe(&steps);
        if steps.iter().any(tenant::Step::stops) {
            return Ok(json!({ "instance": id, "shared_sites": true, "plan": lines,
                "applies": false,
                "note": "Something is in the way; nothing was asked or removed." }));
        }
        let made = directory(
            cx.env,
            "approval.create",
            json!({
                "kind": KIND.name(),
                "subject": id,
                "digest": digest,
                "summary": { "retire": true, "shared_sites": true, "instance": id,
                             "account_id": account_id, "version": instance.version,
                             "revision": revision, "plan": lines,
                             "steps": tenant::summary_steps(&steps) },
                "payload": { "retire": true, "tenant": true, "keep_link": keep_link,
                             "discard_data": discard_data, "steps": steps },
                "caller_id": caller_id,
                "approver_id": approver_id,
            }),
        )
        .await?;
        Ok(json!({
            "instance": id,
            "shared_sites": true,
            "plan": lines,
            "applies": true,
            "approval": made["record"]["id"],
            "waits_until_ms": made["record"]["expires_ms"],
            "note": "Nothing is removed until the person approves this plan with their passkey \
                     on the console's Approvals tab; then the platform runs it once, as you \
                     (instance_retire_apply). If it stops part way, instance_retire_apply \
                     {plan: <this approval>} resumes it.",
        }))
    }

    /// The first `instance_retire_apply` of an approved tenant plan: plans again, refuses
    /// unless the digest (steps, account, record version, inventory revision) is the approved
    /// one, then runs it.
    async fn tenant_start(
        &self,
        cx: &Context<'_>,
        caller_id: &str,
        approval_id: &str,
        jkey: &str,
        got: &Value,
    ) -> worker::Result<Value> {
        let id = got["subject"]
            .as_str()
            .ok_or_else(|| bad(&format!("there is no retire plan approval {approval_id}")))?;
        let keep_link = got["payload"]["keep_link"].as_bool().unwrap_or(false);
        let discard_data = got["payload"]["discard_data"].as_bool().unwrap_or(false);
        let (_, account_id, _, steps, digest) =
            self.tenant_planned(cx, id, keep_link, discard_data).await?;
        let taken = directory(
            cx.env,
            "approval.take",
            json!({ "id": approval_id, "digest": digest, "caller_id": caller_id }),
        )
        .await?;
        if let Some(why) = taken["refused"].as_str() {
            return Err(bad(&format!(
                "the retire plan does not run: {why}. If anything changed since it was approved \
                 (its steps, the account, the record version or the account inventory's \
                 revision), plan again."
            )));
        }
        let j = tenant::Journal::new(id, account_id.as_deref(), caller_id, &steps);
        keep_tenant_journal(cx.env, jkey, &j).await?;
        self.tenant_run(cx, caller_id, jkey, j).await
    }

    /// Runs a tenant journal's remaining steps in order, keeping it after each.
    async fn tenant_run(
        &self,
        cx: &Context<'_>,
        caller_id: &str,
        jkey: &str,
        mut journal: tenant::Journal,
    ) -> worker::Result<Value> {
        if journal.caller_id != caller_id {
            return Err(bad("only the caller the plan was approved for may run it"));
        }
        // The tenant's own link, refreshed, only when a provider step is still to run.
        let account = match journal.account_id.as_deref() {
            Some(wanted) if journal.needs_account() => Some(
                crate::linked::account_for_bound(
                    cx.env,
                    &self.passkeys.host,
                    &journal.instance,
                    wanted,
                )
                .await?,
            ),
            None if journal.needs_account() => {
                return Err(bad("the plan names no linked account to act on"));
            }
            _ => None,
        };
        let mut done = Vec::new();
        while let Some(i) = journal.next() {
            let step = journal.steps[i].clone();
            match self
                .tenant_step(cx, &journal.instance, account.as_ref(), &step)
                .await
            {
                Ok(outcome) => {
                    journal.finish(i);
                    keep_tenant_journal(cx.env, jkey, &journal).await?;
                    done.push(outcome);
                }
                Err(e) => {
                    journal.fail(i, &e.to_string());
                    keep_tenant_journal(cx.env, jkey, &journal).await?;
                    return Ok(json!({
                        "instance": journal.instance, "done": done, "complete": false,
                        "failed": journal.failed,
                        "note": "Nothing after the failed step was tried. Call \
                                 instance_retire_apply again with the same plan to resume.",
                    }));
                }
            }
        }
        Ok(json!({
            "instance": journal.instance, "done": done, "complete": true,
            "note": if done.is_empty() { "This retire plan had already run." } else { "Retired." },
        }))
    }

    /// Runs one tenant step; each is safe to run again.
    async fn tenant_step(
        &self,
        cx: &Context<'_>,
        id: &str,
        account: Option<&Account>,
        step: &tenant::Step,
    ) -> worker::Result<String> {
        use tenant::Step as T;
        let env = cx.env;
        let linked = || account.ok_or_else(|| bad("the linked account is not at hand"));
        let bearer = || -> worker::Result<(String, String)> {
            let a = linked()?;
            Ok((a.bearer.clone().unwrap_or_default(), a.id.clone()))
        };
        // The steps the dedicated path runs the same way.
        let same = match step {
            T::DetachDomain {
                hostname, worker, ..
            } => Some(Step::DetachDomain {
                hostname: hostname.clone(),
                worker: worker.clone(),
            }),
            T::DisableWorkersDev { name, .. } => {
                Some(Step::DisableWorkersDev { name: name.clone() })
            }
            T::DeleteWorker { name, .. } => Some(Step::DeleteWorker { name: name.clone() }),
            T::EmptyBucket {
                name,
                jurisdiction,
                objects,
                more,
                data,
                ..
            } => Some(Step::EmptyBucket {
                name: name.clone(),
                jurisdiction: jurisdiction.clone(),
                objects: *objects,
                more: *more,
                data: data.clone(),
            }),
            T::DeleteBucket {
                name, jurisdiction, ..
            } => Some(Step::DeleteBucket {
                name: name.clone(),
                jurisdiction: jurisdiction.clone(),
            }),
            T::RemoveSiteUser { id, host } => Some(Step::RemoveSiteUser {
                id: id.clone(),
                host: host.clone(),
            }),
            T::RemoveRecord { id } => Some(Step::RemoveRecord { id: id.clone() }),
            _ => None,
        };
        if let Some(same) = same {
            return self.retire_step(cx, id, account, &same).await;
        }
        Ok(match step {
            T::DeleteQueue { name, id: qid, .. } => {
                let (token, acc) = bearer()?;
                delete_gone(&token, &format!("/accounts/{acc}/queues/{qid}")).await?;
                self.tenant_unrecord(env, id, |l| l.queues.retain(|q| q != name))
                    .await?;
                format!("deleted queue {name}")
            }
            T::DeleteContainerApp { name, id: aid, .. } => {
                let (token, acc) = bearer()?;
                delete_gone(
                    &token,
                    &format!("/accounts/{acc}/containers/applications/{aid}"),
                )
                .await?;
                format!("deleted Container application {name}")
            }
            T::DeleteDatabase { name, id: did, .. } => {
                let (token, acc) = bearer()?;
                delete_gone(&token, &format!("/accounts/{acc}/d1/database/{did}")).await?;
                self.tenant_unrecord(env, id, |l| l.databases.retain(|d| d != name))
                    .await?;
                format!("deleted D1 database {name}")
            }
            T::DeleteSecret {
                store,
                name,
                id: sid,
                ..
            } => {
                let (token, acc) = bearer()?;
                delete_gone(
                    &token,
                    &format!("/accounts/{acc}/secrets_store/stores/{store}/secrets/{sid}"),
                )
                .await?;
                format!("deleted Secrets Store secret {name}")
            }
            T::RevokeToken { id: tid, .. } => {
                let (token, acc) = bearer()?;
                super::data_mint::revoke(&token, &acc, tid).await?;
                format!("revoked API token {tid}")
            }
            T::ReleaseTenancy {
                account, revision, ..
            } => {
                super::tenancy::success(
                    directory(
                        env,
                        tenant::OP,
                        json!({ "account": account, "instance": id, "revision": revision }),
                    )
                    .await?,
                )?;
                format!("dropped {id}'s admission and reservations from account {account}")
            }
            T::ForgetKeys { keys } => {
                for key in keys {
                    forget(env, key).await?;
                }
                format!("removed {id}'s per-instance keys")
            }
            T::RevokeLink => crate::linked::forget_tenant(env, &self.passkeys.host, id).await?,
            T::ForgetLink { .. } => crate::linked::forget_link_only(env, id).await?,
            _ => String::new(),
        })
    }

    /// Keeps the tenant's ledger true after a step removed what it records.
    async fn tenant_unrecord(
        &self,
        env: &worker::Env,
        id: &str,
        change: impl FnOnce(&mut super::plan::Ledger),
    ) -> worker::Result<()> {
        if setting(env, &super::plan::ledger_key(id)).await?.is_some() {
            let mut l = ledger(env, id).await?;
            change(&mut l);
            keep_ledger(env, id, &l).await?;
        }
        Ok(())
    }
}

async fn keep_tenant_journal(
    env: &worker::Env,
    key: &str,
    j: &tenant::Journal,
) -> worker::Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": key, "value": serde_json::to_string(j)?, "ttl_ms": JOURNAL_KEPT_MS }),
    )
    .await?;
    Ok(())
}

/// What retiring needs of the Data store (docs/plans/data-dehydrate.md): a `verified` store's
/// report and its bucket's newest upload, read only then.
/// How many objects bucket `b` holds, and whether there are more than counted
/// (`retire::exact_count`): to the end only for a verified Data store's bucket, else one page.
async fn count(
    instance: &record::Instance,
    account: &Account,
    b: &r2::Bucket,
) -> worker::Result<(u64, bool)> {
    if retire::exact_count(instance, &b.name) {
        Ok((r2::list(account, b, "").await?.len() as u64, false))
    } else {
        r2::count_upto(account, b).await
    }
}

async fn retire_data(
    token: &str,
    account_id: &str,
    instance: &record::Instance,
    buckets: &[SeenBucket],
) -> worker::Result<retire::SeenData> {
    let name = crate::data_store::store_name(instance);
    let exists = buckets.iter().any(|b| b.name == name && b.exists);
    Ok(
        match super::data_apply::observe_dehydrate(token, account_id, instance, &name, exists)
            .await?
        {
            Some(seen) => retire::SeenData {
                report: seen.report,
                newest_uploaded_ms: seen.newest_uploaded_ms,
            },
            None => retire::SeenData::default(),
        },
    )
}
