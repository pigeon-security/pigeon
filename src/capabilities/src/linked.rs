//! Linked accounts: another Cloudflare account a person links to an instance with Cloudflare's
//! own OAuth consent screen, so no token passes through a person's hands or a chat.
//!
//! - `linked_setup` registers pigeon's OAuth client in the platform's own account, once, and
//!   keeps its secret and the key that seals linked tokens in the Secrets Store. The Worker reads
//!   them through bindings a later landing adds (`CF_OAUTH_CLIENT_SECRET`, `LINK_KEY`); until
//!   then every link answers "not set up".
//! - On the console, Link (the signed-in person, same origin) sends the browser to Cloudflare;
//!   the callback checks the state it was given, exchanges the code, checks the granted account
//!   against the instance's record, and keeps the tokens sealed with AES-GCM in the Directory.
//! - Unlink forgets the selected tokens with the person's passkey. Confirmed dedicated grants
//!   can be revoked. Shared grants stay available.
//! - [`account_for`] hands other capabilities a linked account's `Account`, refreshing its
//!   access token first when it is about to expire.

use pigeon_core::cloudflare::call;
use pigeon_core::cloudflare_oauth::{self as oauth, Client, Tokens};
use pigeon_core::mcp::Tool;
use pigeon_core::secrets_store::{self, Writer};
use pigeon_core::tokens::{Policy, Scope, Scoped};
use pigeon_core::{Account, crypto};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Headers, Method, Request, Response, Result};

use crate::instances::{self, record::AccountRef};
use crate::users::directory;
use crate::{Call, Capability, Context, Serve, arg, unknown};

/// The Secrets Store names (and binding names) this capability keeps.
pub const CLIENT_SECRET: &str = "CF_OAUTH_CLIENT_SECRET";
pub const LINK_KEY: &str = "LINK_KEY";
/// The Directory key holding the registered client's id.
const CLIENT_KEY: &str = "linked:oauth_client";
/// How long a Link's state is good for.
const STATE_TTL_MS: i64 = 10 * 60_000;
/// How long a link is kept: until unlinked, in practice.
pub(crate) const KEPT_MS: i64 = 100 * 365 * 24 * 3_600_000;

/// What the client asks for: the API token permission names pigeon needs in a linked account,
/// matched against Cloudflare's scope list to find their scope IDs.
pub const PERMISSIONS: [&str; 6] = [
    "Account Settings Read",
    "Zone Read",
    "DNS Write",
    "Workers Scripts Write",
    "Workers Routes Write",
    "Workers R2 Storage Write",
];

/// A linked-account scope one catalogue capability needs beyond [`PERMISSIONS`]
/// (docs/plans/capability-scoping.md, M4): the API token permission name the client asks for,
/// and the OAuth scope id Cloudflare grants for it (from `linked_scopes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityScope {
    pub capability: &'static str,
    pub permission: &'static str,
    pub scope: &'static str,
}

/// The scopes the catalogue capabilities a linked instance may enable need, each its own
/// decision (M4). The client asks for them as optional scopes, so a person may decline one at
/// the consent screen; a link made before one was added, or that declined it, lacks it, and the
/// capability then refuses with "re-link to enable" ([`capability_refusal`]) rather than fail
/// inside Cloudflare.
pub const CAPABILITY_SCOPES: &[CapabilityScope] = &[
    CapabilityScope {
        capability: crate::instances::tenancy::MEMBERSHIP_SCOPE,
        permission: "Memberships Read",
        scope: "memberships.read",
    },
    CapabilityScope {
        capability: "secrets",
        permission: "Secrets Store Write",
        scope: "secrets-store.write",
    },
    // The data store's D1 database (docs/plans/linked-data.md, decision 9); its bucket and
    // Worker need only the base scopes.
    CapabilityScope {
        capability: crate::data_store::NAME,
        permission: "D1 Write",
        scope: "d1.write",
    },
    CapabilityScope {
        capability: crate::data_store::BACKUP_SCOPES,
        permission: "Queues Write",
        scope: "queues.write",
    },
    CapabilityScope {
        capability: crate::instances::data_ingest_runtime::SCOPE,
        permission: "Workers Containers Write",
        scope: "containers.write",
    },
    // Optional, and powerful: lets an approved data plan mint the multipart publisher's one
    // bucket-scoped R2 token (`data.multipart_mint`, docs/plans/multipart-enable.md). Pigeon
    // mints no other shape; leave it ungranted to use your own key instead.
    CapabilityScope {
        capability: crate::instances::data_mint::SCOPE,
        permission: "Account API Tokens Write",
        scope: "account-api-tokens.write",
    },
    // Email Routing on the instance's zone: the catch-all rule, the forward destinations and
    // turning routing on. Its DNS review needs only the base DNS Write.
    CapabilityScope {
        capability: crate::email::NAME,
        permission: "Email Routing Rules Write",
        scope: "email-routing-rule.write",
    },
    CapabilityScope {
        capability: crate::email::NAME,
        permission: "Email Routing Addresses Write",
        scope: "email-routing-address.write",
    },
    CapabilityScope {
        capability: crate::email::NAME,
        permission: "Zone Settings Write",
        scope: "zone-settings.write",
    },
];

/// Every permission the client asks for: [`PERMISSIONS`], then each capability's
/// ([`CAPABILITY_SCOPES`]).
pub fn requested_permissions() -> Vec<&'static str> {
    let mut out = PERMISSIONS.to_vec();
    for c in CAPABILITY_SCOPES {
        if !out.contains(&c.permission) {
            out.push(c.permission);
        }
    }
    out
}

/// Whether a link whose granted scopes are `granted` (Cloudflare's space-separated `scope`)
/// holds `scope`: `None` when Cloudflare did not report the granted scopes.
pub fn grants(granted: Option<&str>, scope: &str) -> Option<bool> {
    granted.map(|g| g.split_whitespace().any(|s| s == scope))
}

/// Why `instance`'s link, granted `granted`, cannot serve `capability`: a scope the capability
/// needs that the link was not granted. `None` when it holds them all, or when Cloudflare did not
/// report what it granted (the call then speaks for itself, through [`explain`]).
pub fn capability_refusal(
    instance: &str,
    capability: &str,
    granted: Option<&str>,
) -> Option<String> {
    let lacking: Vec<&CapabilityScope> = CAPABILITY_SCOPES
        .iter()
        .filter(|c| c.capability == capability && grants(granted, c.scope) == Some(false))
        .collect();
    if lacking.is_empty() {
        return None;
    }
    let names: Vec<String> = lacking
        .iter()
        .map(|c| format!("{} ({})", c.permission, c.scope))
        .collect();
    Some(format!(
        "The link to {instance} does not grant {}, which {capability} needs: re-link {instance} \
         (Instances › {instance} › Overview, Link) and allow it, to enable {capability}.",
        names.join(", ")
    ))
}

/// Every capability `granted` lacks a scope for, for `linked_status`: empty when it holds them
/// all or Cloudflare did not say. Shared Sites admission checks its optional scope when reviewed.
pub fn relink_for(granted: Option<&str>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = CAPABILITY_SCOPES
        .iter()
        .filter(|c| c.scope != "memberships.read" && grants(granted, c.scope) == Some(false))
        .map(|c| c.capability)
        .collect();
    out.dedup();
    out
}

/// A linked-account call's error, read for `capability`: Cloudflare's refusal of the link's
/// token (403, or its authentication error 10000) becomes "re-link to enable", since a link made
/// before the capability's scope was added fails that way when Cloudflare did not report what it
/// granted. Any other error is kept as it is.
pub fn explain(instance: &str, capability: &str, error: &str) -> String {
    let refused = error.contains(": 403:") || error.contains("10000");
    let needs: Vec<&str> = CAPABILITY_SCOPES
        .iter()
        .filter(|c| c.capability == capability)
        .map(|c| c.permission)
        .collect();
    if refused && !needs.is_empty() {
        format!(
            "Cloudflare refused {instance}'s link for {capability} ({error}). The link may predate \
             {}: re-link {instance} (Instances › {instance} › Overview, Link) and allow it, to \
             enable {capability}.",
            needs.join(", ")
        )
    } else {
        error.to_string()
    }
}

/// The capability.
pub struct Linked {
    /// The platform's host, where the callback is.
    pub host: String,
}

/// A link as kept in the Directory: the account, who linked it, and the sealed tokens.
#[derive(Serialize, Deserialize, Clone)]
pub struct Link {
    pub instance: String,
    pub account_id: String,
    pub account_name: String,
    pub linked_by: String,
    /// The authenticated Pigeon person at OAuth start. Older links kept only a display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_by_id: Option<String>,
    pub linked_ms: i64,
    pub expires_at_ms: f64,
    pub scope: Option<String>,
    /// `Tokens`, as JSON, sealed with `LINK_KEY` and the instance id as associated data.
    pub sealed: String,
    /// The last time a refresh worked, and the last refusal, if any.
    pub refreshed_ms: Option<i64>,
    pub failed: Option<String>,
}

impl Link {
    pub fn owned_by(&self, person_id: &str) -> bool {
        !person_id.is_empty() && self.linked_by_id.as_deref() == Some(person_id)
    }
}

/// What the console shows of a link: never a token.
pub fn status(link: Option<&Link>, now_ms: f64) -> Value {
    match link {
        None => json!({ "status": "not linked" }),
        Some(l) if l.failed.is_some() => json!({
            "status": "refresh failed", "account_id": l.account_id, "why": l.failed,
        }),
        Some(l) => {
            let mut v = json!({
                "status": "linked", "account_id": l.account_id, "account_name": l.account_name,
                "linked_by": l.linked_by, "linked_ms": l.linked_ms,
                "owner_id_recorded": l.linked_by_id.is_some(),
                "access_expires_ms": l.expires_at_ms, "scope": l.scope,
                "fresh": l.expires_at_ms > now_ms,
            });
            // The capabilities this link cannot serve until it is linked again (M4).
            let relink = relink_for(l.scope.as_deref());
            if !relink.is_empty() {
                v["relink_for"] = json!(relink);
            }
            v
        }
    }
}

/// The scope IDs for every permission the client asks for ([`requested_permissions`]) in
/// Cloudflare's scope list (`{id, name}` entries), and the names it does not have. Answers in
/// that order.
pub fn scope_ids(listed: &Value) -> (Vec<String>, Vec<String>) {
    let mut ids = Vec::new();
    let mut missing = Vec::new();
    for want in requested_permissions() {
        let found = listed.as_array().and_then(|all| {
            all.iter()
                .find(|s| {
                    s["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(want))
                })
                .and_then(|s| s["id"].as_str())
        });
        match found {
            Some(id) => ids.push(id.to_string()),
            None => missing.push(want.to_string()),
        }
    }
    (ids, missing)
}

/// The capability scopes the client registered as `registered` does not ask for yet.
pub fn scopes_to_add(registered: &[String]) -> Vec<&'static CapabilityScope> {
    CAPABILITY_SCOPES
        .iter()
        .filter(|c| !registered.iter().any(|r| r == c.scope))
        .collect()
}

/// Of the scope ids the client asks for, those a person may decline at the consent screen:
/// every capability's ([`CAPABILITY_SCOPES`]); the base ones every link needs are required.
pub fn optional_scopes(ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| CAPABILITY_SCOPES.iter().any(|c| c.scope == id.as_str()))
        .cloned()
        .collect()
}

/// What the planned per-instance data Worker (docs/plans/data-worker.md) would need a linked
/// account to grant, as words to look for in Cloudflare's scope names.
pub const DATA_NEEDS: [&str; 9] = [
    "Pipelines",
    "Data Catalog",
    "Email Routing",
    "Zone Settings",
    "Workers AI",
    "API Tokens",
    "Vectorize",
    "Queues",
    "D1",
];

/// For each of `needs`, the scopes in Cloudflare's list (`{id, name, ...}` entries) whose name
/// contains it, ignoring case: an empty list means no OAuth scope offers it. Pure.
pub fn needs_found(listed: &Value, needs: &[&str]) -> Value {
    let all = listed.as_array().cloned().unwrap_or_default();
    let mut out = serde_json::Map::new();
    for need in needs {
        let want = need.to_ascii_lowercase();
        let found: Vec<Value> = all
            .iter()
            .filter(|s| {
                s["name"]
                    .as_str()
                    .is_some_and(|n| n.to_ascii_lowercase().contains(&want))
            })
            .map(|s| json!({ "id": s["id"], "name": s["name"] }))
            .collect();
        out.insert((*need).to_string(), Value::Array(found));
    }
    Value::Object(out)
}

/// Which granted account a link may take for an instance whose record names `wanted`: that one
/// when the grant has it; the only one when the record names none; otherwise why not.
pub fn choose_account(
    wanted: Option<&str>,
    granted: &[(String, String)],
) -> std::result::Result<(String, String), String> {
    match wanted {
        Some(id) => granted
            .iter()
            .find(|(g, _)| g == id)
            .cloned()
            .ok_or_else(|| format!("the grant does not include account {id}, which the instance names")),
        None => match granted {
            [one] => Ok(one.clone()),
            [] => Err("the grant includes no account".into()),
            _ => Err("the grant includes several accounts: set account.account_id in the instance's record to choose one".into()),
        },
    }
}

fn bad(why: &str) -> Error {
    Error::RustError(why.to_string())
}

fn now_ms() -> f64 {
    worker::js_sys::Date::now()
}

pub(crate) fn key(instance: &str) -> String {
    format!("link:{instance}")
}

async fn setting(env: &Env, key: &str) -> Result<Option<String>> {
    Ok(
        match directory(env, "setting.get", json!({ "key": key })).await? {
            Value::String(s) => Some(s),
            _ => None,
        },
    )
}

async fn keep(env: &Env, key: &str, value: &str, ttl_ms: i64) -> Result<()> {
    directory(
        env,
        "setting.put",
        json!({ "key": key, "value": value, "ttl_ms": ttl_ms }),
    )
    .await?;
    Ok(())
}

/// A safety classification computed from both approved records and persisted links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountUse {
    Dedicated,
    Shared,
    Unknown,
}

/// The selected instance partly owns only its access; a sibling or uncertain state prevents
/// provider revocation.
pub fn sibling_account_use(
    instance: &str,
    account: &str,
    approved: &[(String, Option<String>)],
    linked: &[(String, Option<String>)],
) -> AccountUse {
    if account.is_empty() {
        return AccountUse::Unknown;
    }
    let mut siblings = approved
        .iter()
        .chain(linked)
        .filter(|(id, _)| id != instance);
    if siblings
        .clone()
        .any(|(_, other)| other.as_deref() == Some(account))
    {
        return AccountUse::Shared;
    }
    if siblings.any(|(_, account)| account.is_none())
        || approved
            .iter()
            .chain(linked)
            .any(|(id, bound)| id == instance && bound.as_deref() != Some(account))
    {
        return AccountUse::Unknown;
    }
    AccountUse::Dedicated
}

/// An installing shared link accepts only explicit, approved opt-ins to this account.
pub fn shared_link_allowed(
    instance: &str,
    account: &str,
    approved: &[(String, bool)],
    linked: &[(String, Option<String>)],
) -> bool {
    approved
        .iter()
        .any(|(id, shared)| id == instance && *shared)
        && approved.iter().all(|(_, shared)| *shared)
        && linked.iter().all(|(id, bound)| {
            id == instance
                || bound.as_ref().is_some_and(|bound| {
                    bound != account || approved.iter().any(|(approved_id, _)| approved_id == id)
                })
        })
}

pub(crate) async fn account_use(env: &Env, instance: &str, account: &str) -> Result<AccountUse> {
    let usage = directory(
        env,
        "linked.account_usage",
        json!({ "instance": instance, "account": account }),
    )
    .await?;
    Ok(serde_json::from_value(usage)?)
}

async fn saved_link(env: &Env, instance: &str) -> Result<Option<String>> {
    Ok(setting(env, &key(instance))
        .await?
        .filter(|text| !text.is_empty()))
}

pub(crate) async fn unlink_digest(env: &Env, instance: &str) -> Result<Option<String>> {
    Ok(saved_link(env, instance)
        .await?
        .as_deref()
        .map(pigeon_core::oauth::hash))
}

/// The link for `instance`, if there is one.
pub async fn link(env: &Env, instance: &str) -> Result<Option<Link>> {
    Ok(saved_link(env, instance)
        .await?
        .map(|text| serde_json::from_str(&text))
        .transpose()?)
}

async fn replace_saved_link(
    env: &Env,
    at: &str,
    prior: &str,
    next: &str,
    ttl_ms: i64,
) -> Result<()> {
    let changed = directory(
        env,
        "setting.replace",
        json!({ "key": at, "previous": prior, "value": next, "ttl_ms": ttl_ms }),
    )
    .await?;
    if changed != true {
        return Err(bad("the instance link changed; reload it and try again"));
    }
    Ok(())
}

pub(crate) fn revoke_key(account: &str) -> String {
    format!("linked:revoking:{account}")
}

/// Stop an in-flight OAuth callback from installing a new link while revoking this grant.
pub(crate) const REVOKE_LEASE_MS: i64 = 10 * 60_000;

async fn forget_current(env: &Env, instance: &str, prior: &str) -> Result<()> {
    let result = directory(
        env,
        "linked.forget",
        json!({"instance": instance, "previous": prior}),
    )
    .await?;
    if result != true {
        return Err(bad(
            "the instance link changed or a shared apply is active; review unlink again",
        ));
    }
    Ok(())
}

/// Forgets the selected link without touching a grant shared with sibling instances.
pub(crate) async fn forget_link_only(env: &Env, instance: &str) -> Result<String> {
    let Some(prior) = saved_link(env, instance).await? else {
        return Ok(format!("{instance} was not linked."));
    };
    forget_current(env, instance, &prior).await?;
    Ok(kept_grant(instance, AccountUse::Shared))
}

/// A retired Shared Sites tenant's link: forgets exactly this link, then revokes its own
/// refresh token, the grant its own OAuth consent made. Sibling links and their grants are
/// never read or touched. A token Cloudflare no longer honours (already revoked, or expired)
/// is not an error: the link is gone either way, and no access token is refreshed for it.
pub(crate) async fn forget_tenant(env: &Env, host: &str, instance: &str) -> Result<String> {
    let Some(prior) = saved_link(env, instance).await? else {
        return Ok(format!("{instance} was not linked."));
    };
    let link: Link = serde_json::from_str(&prior)?;
    forget_current(env, instance, &prior).await?;
    let revoked = async {
        let k = sealing_key(env).await?;
        let tokens: Tokens =
            serde_json::from_slice(&crypto::open(&k, &link.sealed, instance.as_bytes()).await?)?;
        let Some(refresh) = tokens.refresh else {
            return Ok(false);
        };
        let (client, secret) = client(env, host).await?;
        oauth::revoke(&client.client_id, &secret, &refresh).await?;
        Ok::<bool, Error>(true)
    }
    .await;
    Ok(match revoked {
        Ok(true) => format!(
            "{instance}'s link is forgotten and its own grant was revoked. Sibling links are unchanged."
        ),
        _ => format!(
            "{instance}'s link is forgotten. Cloudflare did not confirm revoking its own grant \
             (it may already have ended). Sibling links are unchanged."
        ),
    })
}

fn kept_grant(instance: &str, usage: AccountUse) -> String {
    let why = match usage {
        AccountUse::Shared => "other instances use the same account",
        _ => "exclusive use of its account could not be confirmed",
    };
    format!("{instance}'s link is forgotten. Its Cloudflare grant was kept because {why}.")
}

/// Unlinks only the selected instance. Revocation requires confirmed exclusive account use
/// both before removing the exact link and immediately before the provider call.
pub(crate) async fn forget(env: &Env, host: &str, instance: &str) -> Result<String> {
    forget_matching(env, host, instance, None).await
}

async fn forget_matching(
    env: &Env,
    host: &str,
    instance: &str,
    expected: Option<&str>,
) -> Result<String> {
    let Some(prior) = saved_link(env, instance).await? else {
        return Ok(format!("{instance} was not linked."));
    };
    if expected.is_some_and(|expected| expected != pigeon_core::oauth::hash(&prior)) {
        return Err(bad("the approved link changed; review unlink again"));
    }
    let link: Link = serde_json::from_str(&prior)?;
    let usage = account_use(env, instance, &link.account_id)
        .await
        .unwrap_or(AccountUse::Unknown);
    forget_current(env, instance, &prior).await?;
    if usage != AccountUse::Dedicated {
        return Ok(kept_grant(instance, usage));
    }
    let revoked = revoke_grant(env, host, instance, &link).await;
    Ok(match revoked {
        Ok(Some(usage)) => kept_grant(instance, usage),
        Ok(None) => format!(
            "{instance} is unlinked and its grant was revoked. Cloudflare resources remain available."
        ),
        Err(_) => {
            format!("{instance} is unlinked. Cloudflare did not confirm revocation of its grant.")
        }
    })
}

/// Revokes `link`'s refresh token at Cloudflare, once the Directory confirms (under a short
/// lease that holds off a new link for the account meanwhile) that `instance` still uses its
/// account alone. `Ok(None)`: revoked; `Ok(Some(usage))`: kept, and why.
async fn revoke_grant(
    env: &Env,
    host: &str,
    instance: &str,
    link: &Link,
) -> Result<Option<AccountUse>> {
    let k = sealing_key(env).await?;
    let tokens: Tokens =
        serde_json::from_slice(&crypto::open(&k, &link.sealed, instance.as_bytes()).await?)?;
    let (client, secret) = client(env, host).await?;
    let Some(refresh) = tokens.refresh else {
        return Ok(Some(AccountUse::Unknown));
    };
    let lease = pigeon_core::webauthn::random()?;
    let usage: AccountUse = serde_json::from_value(
        directory(
            env,
            "linked.revoke.claim",
            json!({
                "instance": instance, "account": link.account_id, "lease": lease,
            }),
        )
        .await?,
    )?;
    if usage != AccountUse::Dedicated {
        return Ok(Some(usage));
    }
    let revoked = oauth::revoke(&client.client_id, &secret, &refresh).await;
    // If release fails, the short lease expires and subsequent link attempts can proceed.
    let _ = directory(
        env,
        "setting.replace",
        json!({
            "key": revoke_key(&link.account_id), "previous": lease, "value": "", "ttl_ms": 1,
        }),
    )
    .await;
    revoked?;
    Ok(None)
}

// ---- relink through a card (docs/plans/console-approvals-home.md, "Relink through a card") ----

/// The console write that unlinks an instance.
pub const UNLINK: &str = "linked-unlink";
/// The card write that swaps in the link Cloudflare answered for a card ([`Pending`]).
pub const RELINK: &str = "linked-relink";
/// The `console::write::ACTIONS` ids this capability makes; any other is refused.
pub const WRITES: &[&str] = &[UNLINK, RELINK];
/// How long a pending link waits for its card's approval.
pub const PENDING_TTL_MS: i64 = 30 * 60_000;

/// Where an instance's pending link is kept.
pub fn pending_key(instance: &str) -> String {
    format!("linked:pending:{instance}")
}

/// A link Cloudflare answered for a relink card, kept sealed (its tokens as a [`Link`] keeps
/// them) until the card is approved, or for [`PENDING_TTL_MS`]. Never saved as the instance's
/// link by the callback.
#[derive(Serialize, Deserialize, Clone)]
pub struct Pending {
    /// The card that asked for it.
    pub card: String,
    /// The digest of the link it replaces, as it was when the person was sent to Cloudflare.
    pub previous: Option<String>,
    /// When Cloudflare answered.
    pub answered_ms: i64,
    pub link: Link,
}

/// Whether `s` is a card id as a write target names one: 1 to 200 base64url characters.
fn card_id(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Where a card's page is: the instance's app page, at the card.
pub fn card_url(instance: &str, card: &str) -> String {
    format!("/app/{instance}#card-{card}")
}

/// The scopes `record`'s capabilities need its link to grant, beyond the base ones every link
/// has: those its Data store, backup, owned ingest keys, multipart key minting, Backblaze runner
/// and email need, as the data plan asks for them (`instances.rs`, `linked_data`), and Secrets
/// Store Write for keys stored in its account.
pub fn needed_scopes(record: &instances::record::Instance) -> Vec<&'static CapabilityScope> {
    use crate::instances::{data_ingest_runtime, data_mint};
    let mut wanted: Vec<&str> = Vec::new();
    if crate::data_store::enabled(record) {
        wanted.push(crate::data_store::NAME);
        // A backup, or an export alone, which runs on the backup queue with its key in the store.
        let queued = crate::data_store::queued(record);
        if queued {
            wanted.push(crate::data_store::BACKUP_SCOPES);
        }
        if queued
            || crate::ingest::connections::uses_owned_credentials(record)
            || data_mint::wanted(record)
        {
            wanted.push("secrets");
        }
        if data_mint::mints(record) {
            wanted.push(data_mint::SCOPE);
        }
        if data_ingest_runtime::configured(record).is_some() {
            wanted.push(data_ingest_runtime::SCOPE);
        }
    }
    if crate::email::enabled(record) {
        wanted.push(crate::email::NAME);
    }
    CAPABILITY_SCOPES
        .iter()
        .filter(|c| wanted.contains(&c.capability))
        .collect()
}

/// The checks of a pending link for `record` at `now_ms` (`write_probe` of [`RELINK`]): that
/// Cloudflare answered, for the record's account, with every scope the instance needs, and
/// until when it waits. Pure, so the smoke suite runs it on made-up links.
pub fn relink_checks(
    record: &instances::record::Instance,
    pending: Option<&Pending>,
    now_ms: i64,
) -> Vec<crate::cards::Check> {
    use crate::cards::{Check, Status};
    let Some(p) = pending else {
        return vec![Check::new(
            "pending",
            "Cloudflare",
            Status::Pending,
            "Waiting for Cloudflare: press Continue at Cloudflare on this card and allow access.",
        )];
    };
    let mut checks = vec![Check::new(
        "pending",
        "Cloudflare",
        Status::Ok,
        format!(
            "Cloudflare answered for {} ({}).",
            p.link.account_name, p.link.account_id
        ),
    )];
    let wanted = match &record.account {
        AccountRef::Linked { account_id } => account_id.as_deref(),
        AccountRef::Home => None,
    };
    checks.push(match wanted {
        Some(id) if id != p.link.account_id => Check::new(
            "account",
            "Account",
            Status::Fail,
            format!(
                "Cloudflare granted another account than {}'s. Continue at Cloudflare again and pick the shared account {id}.",
                record.id
            ),
        )
        .code(format!("account_mismatch \u{b7} got {}", p.link.account_id)),
        Some(id) => Check::new(
            "account",
            "Account",
            Status::Ok,
            format!("The account {id}, as the record names."),
        ),
        None => Check::new(
            "account",
            "Account",
            Status::Ok,
            format!(
                "The record names no account; the link takes {}.",
                p.link.account_id
            ),
        ),
    });
    let needed = needed_scopes(record);
    let lacking: Vec<&&CapabilityScope> = needed
        .iter()
        .filter(|c| grants(p.link.scope.as_deref(), c.scope) == Some(false))
        .collect();
    let names = |list: &[&&CapabilityScope]| {
        list.iter()
            .map(|c| c.permission)
            .collect::<Vec<_>>()
            .join(", ")
    };
    checks.push(if p.link.scope.is_none() {
        Check::new(
            "scope",
            "Scopes",
            Status::Warn,
            "Cloudflare did not say which scopes it granted; a capability that lacks one will ask to relink.",
        )
    } else if lacking.is_empty() {
        let all: Vec<&&CapabilityScope> = needed.iter().collect();
        Check::new(
            "scope",
            "Scopes",
            Status::Ok,
            if all.is_empty() {
                "Every base scope; no capability on this instance needs more.".to_string()
            } else {
                format!("Every scope this instance needs: {}.", names(&all))
            },
        )
    } else {
        Check::new(
            "scope",
            "Scopes",
            Status::Fail,
            format!(
                "The new link lacks {}. Continue at Cloudflare again and allow {}.",
                names(&lacking),
                if lacking.len() == 1 { "it" } else { "them" }
            ),
        )
        .code(format!(
            "missing: {}",
            lacking
                .iter()
                .map(|c| c.scope)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    });
    let left = (p.answered_ms + PENDING_TTL_MS - now_ms) / 60_000;
    checks.push(if left <= 0 {
        Check::new(
            "expiry",
            "Expiry",
            Status::Fail,
            "Cloudflare's answer is no longer held. Continue at Cloudflare again.",
        )
    } else {
        Check::new(
            "expiry",
            "Expiry",
            Status::Ok,
            format!("Held for {left} more minutes: approve before then."),
        )
    });
    checks
}

async fn pending(env: &Env, instance: &str) -> Result<Option<Pending>> {
    Ok(setting(env, &pending_key(instance))
        .await?
        .filter(|text| !text.is_empty())
        .map(|text| serde_json::from_str(&text))
        .transpose()?)
}

/// A secret this capability keeps, through its binding; `None` until the binding exists.
async fn secret(env: &Env, name: &str) -> Option<String> {
    let binding = env.secret_store(name).ok()?;
    secrets_store::read(&binding).await.ok().flatten()
}

pub(crate) async fn sealing_key(env: &Env) -> Result<[u8; 32]> {
    let text = secret(env, LINK_KEY)
        .await
        .ok_or_else(|| bad("linking is not set up yet: LINK_KEY is not bound"))?;
    crypto::key_from(&text).ok_or_else(|| bad("LINK_KEY is not a 32-byte key"))
}

async fn client(env: &Env, host: &str) -> Result<(Client, String)> {
    let client_id = setting(env, CLIENT_KEY)
        .await?
        .ok_or_else(|| bad("linking is not set up yet: run linked_setup"))?;
    let secret = secret(env, CLIENT_SECRET)
        .await
        .ok_or_else(|| bad("linking is not set up yet: CF_OAUTH_CLIENT_SECRET is not bound"))?;
    let scopes = setting(env, "linked:oauth_scopes")
        .await?
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default();
    Ok((
        Client {
            client_id,
            redirect_uri: format!("https://{host}/linked/callback"),
            scopes,
        },
        secret,
    ))
}

/// A linked account as an `Account` whose calls use its granted access token, refreshed first
/// when under five minutes remain. The new tokens are kept before the access token is used,
/// since a refresh token may work only once.
pub async fn account_for(env: &Env, host: &str, instance: &str) -> Result<Account> {
    account_for_checked(env, host, instance, None).await
}

/// `instance`'s linked account for `capability`: refused with "re-link to enable" when its
/// link was not granted a scope the capability needs ([`capability_refusal`]), before any
/// token is opened or refreshed.
pub async fn account_for_capability(
    env: &Env,
    host: &str,
    instance: &str,
    capability: &str,
) -> Result<Account> {
    let l = link(env, instance)
        .await?
        .ok_or_else(|| bad(&format!("instance {instance} is not linked")))?;
    if let Some(why) = capability_refusal(instance, capability, l.scope.as_deref()) {
        return Err(bad(&why));
    }
    account_for(env, host, instance).await
}

/// The same existing linked grant, with its account matched before opening or refreshing it.
pub(crate) async fn account_for_bound(
    env: &Env,
    host: &str,
    instance: &str,
    account: &str,
) -> Result<Account> {
    account_for_checked(env, host, instance, Some(account)).await
}

async fn account_for_checked(
    env: &Env,
    host: &str,
    instance: &str,
    account: Option<&str>,
) -> Result<Account> {
    account_for_key(env, host, instance, &key(instance), account).await
}

/// A moved instance's source account, through the link the move kept for it
/// (docs/plans/instance-account-move.md): only for reading the source zone and copying its
/// data during the zone move, and for the later cleanup.
pub(crate) async fn moved_source_account(
    env: &Env,
    host: &str,
    instance: &str,
    account: &str,
) -> Result<Account> {
    let at = crate::instances::account_move::source_link_key(instance);
    account_for_key(env, host, instance, &at, Some(account)).await
}

/// The link kept at `at` (sealed for `instance`) as an account, refreshed and kept back there.
async fn account_for_key(
    env: &Env,
    host: &str,
    instance: &str,
    at: &str,
    account: Option<&str>,
) -> Result<Account> {
    let prior = setting(env, at)
        .await?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| bad(&format!("instance {instance} is not linked")))?;
    let mut l: Link = serde_json::from_str(&prior)?;
    if account.is_some_and(|id| id != l.account_id) {
        return Err(bad(
            "linked account differs from the approved publishing record",
        ));
    }
    let k = sealing_key(env).await?;
    let opened = crypto::open(&k, &l.sealed, instance.as_bytes()).await?;
    let mut tokens: Tokens = serde_json::from_slice(&opened)?;
    if oauth::needs_refresh(&tokens, now_ms()) {
        let (c, secret) = client(env, host).await?;
        let refresh = tokens
            .refresh
            .clone()
            .ok_or_else(|| bad("the link has no refresh token: link it again"))?;
        match oauth::refresh(&c.client_id, &secret, &refresh, now_ms()).await {
            Ok(t) => {
                tokens = t;
                l.sealed =
                    crypto::seal(&k, &serde_json::to_vec(&tokens)?, instance.as_bytes()).await?;
                l.expires_at_ms = tokens.expires_at_ms;
                l.refreshed_ms = Some(now_ms() as i64);
                l.failed = None;
                replace_saved_link(env, at, &prior, &serde_json::to_string(&l)?, KEPT_MS).await?;
            }
            Err(e) => {
                l.failed = Some(e.to_string());
                replace_saved_link(env, at, &prior, &serde_json::to_string(&l)?, KEPT_MS).await?;
                return Err(bad(&format!(
                    "the link to {instance} could not refresh: link it again ({e})"
                )));
            }
        }
    }
    Ok(Account {
        id: l.account_id,
        parent: String::new(),
        secrets_store: String::new(),
        bearer: Some(tokens.access),
        token_ledger: None,
    })
}

impl Linked {
    /// Registers pigeon's OAuth client in the platform's own account, once, and keeps its secret
    /// and a fresh sealing key in the Secrets Store. Safe to run twice: an existing client is
    /// kept, and the key is never replaced (that would make every link unreadable). When a
    /// capability's scope was added since ([`CAPABILITY_SCOPES`]), it updates the existing
    /// client's scopes instead, so new links ask for it; existing links keep what they were
    /// granted until a person links them again.
    async fn setup(&self, cx: &Context<'_>) -> Result<Value> {
        let existing = setting(cx.env, CLIENT_KEY).await?;
        let registered: Vec<String> = setting(cx.env, "linked:oauth_scopes")
            .await?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default();
        let adding = scopes_to_add(&registered);
        if let Some(id) = &existing
            && adding.is_empty()
        {
            return Ok(json!({ "client_id": id, "done": "already set up" }));
        }
        let account = cx.account;
        let token = Scoped::open(
            account,
            "oauth-client",
            vec![Policy::new(Scope::Account, &["OAuth Client Write"])],
        )
        .await?;
        let made = async {
            let listed = call(token.value(), Method::Get, "/oauth/scopes", None).await?;
            let (scopes, missing) = scope_ids(&listed);
            if !missing.is_empty() {
                return Err(bad(&format!(
                    "Cloudflare lists no OAuth scope for: {}",
                    missing.join(", ")
                )));
            }
            let optional = optional_scopes(&scopes);
            if let Some(id) = &existing {
                let body = json!({ "scopes": scopes, "optional_scopes": optional });
                let path = format!("/accounts/{}/oauth_clients/{id}", account.id);
                call(token.value(), Method::Patch, &path, Some(&body)).await?;
                return Ok((Value::Null, scopes));
            }
            let body = json!({
                "client_name": "pigeon",
                "redirect_uris": [format!("https://{}/linked/callback", self.host)],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "client_secret_basic",
                "scopes": scopes,
                "optional_scopes": optional,
            });
            let path = format!("/accounts/{}/oauth_clients", account.id);
            let v = call(token.value(), Method::Post, &path, Some(&body)).await?;
            Ok((v, scopes))
        }
        .await;
        let (made, scopes) = token.finish(made).await?;
        if let Some(id) = existing {
            keep(
                cx.env,
                "linked:oauth_scopes",
                &serde_json::to_string(&scopes)?,
                KEPT_MS,
            )
            .await?;
            let capabilities: Vec<&str> = adding.iter().map(|c| c.capability).collect();
            return Ok(json!({
                "client_id": id,
                "done": "scopes updated",
                "added": adding.iter().map(|c| c.scope).collect::<Vec<_>>(),
                "next": format!(
                    "existing links keep what they were granted: re-link each instance that \
                     enables {} to grant the new scopes",
                    capabilities.join(", ")
                ),
            }));
        }
        let id = made["client_id"]
            .as_str()
            .or_else(|| made["id"].as_str())
            .ok_or_else(|| bad("the new OAuth client came back without its id"))?
            .to_string();
        let client_secret = made["client_secret"]
            .as_str()
            .ok_or_else(|| bad("the new OAuth client came back without its secret"))?;
        let writer = Writer::open(account).await?;
        let key = crypto_key()?;
        let written = async {
            writer
                .put_scoped(
                    CLIENT_SECRET,
                    client_secret,
                    "pigeon's OAuth client, by linked_setup",
                    &[secrets_store::WORKERS],
                )
                .await?;
            if !writer.list().await?.iter().any(|s| s.name == LINK_KEY) {
                writer
                    .put_scoped(
                        LINK_KEY,
                        &key,
                        "seals linked accounts' tokens, by linked_setup",
                        &[secrets_store::WORKERS],
                    )
                    .await?;
            }
            Ok(())
        }
        .await;
        writer.finish(written).await?;
        keep(cx.env, CLIENT_KEY, &id, KEPT_MS).await?;
        keep(
            cx.env,
            "linked:oauth_scopes",
            &serde_json::to_string(&scopes)?,
            KEPT_MS,
        )
        .await?;
        Ok(json!({
            "client_id": id,
            "scopes": scopes,
            "next": "land the CF_OAUTH_CLIENT_SECRET and LINK_KEY bindings in wrangler.toml",
        }))
    }

    /// Starts linking `instance`: its record must be a linked one; answers Cloudflare's consent
    /// URL with a state that only this callback, within ten minutes, will take. With `card` (a
    /// relink card's id), the callback keeps Cloudflare's answer pending for that card instead
    /// of saving it ([`Pending`]).
    async fn begin(&self, env: &Env, body: &Value, person: &crate::users::User) -> Result<Value> {
        let instance = arg(body, "instance")?;
        let card = match &body["card"] {
            Value::Null => None,
            Value::String(c) if card_id(c) => Some(c.clone()),
            _ => return Err(bad("`card` is not a card's id")),
        };
        // Linking an account is a write to the instance: operator or above on it
        // (docs/plans/membership.md).
        crate::membership::require(
            env,
            person,
            Some(instance),
            crate::membership::Role::Operator,
        )
        .await?;
        let record = instances::one(env, instance)
            .await?
            .ok_or_else(|| bad("no such instance"))?;
        if !matches!(record.account, AccountRef::Linked { .. }) {
            return Err(bad(
                "this instance runs in the platform's own account: there is nothing to link",
            ));
        }
        let (c, _) = client(env, &self.host).await?;
        let verifier = oauth::verifier()?;
        let state = pigeon_core::webauthn::random()?;
        let previous = saved_link(env, instance).await?;
        let previous_digest = previous.as_deref().map(pigeon_core::oauth::hash);
        let mut pending = json!({
            "instance": instance, "version": record.version, "verifier": verifier,
            "person": person.name, "person_id": person.id, "previous": previous_digest,
        });
        if let Some(card) = card {
            pending["card"] = json!(card);
        }
        keep(
            env,
            &format!("linked:state:{state}"),
            &pending.to_string(),
            STATE_TTL_MS,
        )
        .await?;
        Ok(json!({ "url": oauth::authorize_url(&c, &state, &oauth::challenge(&verifier)) }))
    }

    /// The consent screen's redirect: checks the state, exchanges the code, checks the account
    /// against the record, and keeps the link. Answers a page that says what happened. When the
    /// state names a card, the link is kept pending for it instead ([`Pending`]), even for
    /// another account (the card's check says so), and `back` is set to the card's page.
    async fn callback(&self, env: &Env, query: &str, back: &mut Option<String>) -> Result<String> {
        let (code, state) = oauth::callback_params(query).map_err(|e| bad(&e))?;
        let skey = format!("linked:state:{state}");
        let pending: Value = serde_json::from_str(
            &setting(env, &skey)
                .await?
                .ok_or_else(|| bad("this link has expired or was used: start again"))?,
        )?;
        keep(env, &skey, "", 1).await?;
        let person_id = pending["person_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                bad("This linking request predates authenticated ownership. Start linking again.")
            })?;
        let instance = pending["instance"].as_str().unwrap_or_default();
        let card = pending["card"].as_str().filter(|c| card_id(c));
        if let Some(card) = card {
            *back = Some(card_url(instance, card));
        }
        let record = instances::one(env, instance)
            .await?
            .filter(|record| pending["version"].as_u64() == Some(record.version))
            .ok_or_else(|| bad("the instance changed while linking: start again"))?;
        let previous = saved_link(env, instance).await?;
        let previous_digest = previous.as_deref().map(pigeon_core::oauth::hash);
        if previous_digest.as_deref() != pending["previous"].as_str() {
            return Err(bad("the instance link changed while linking: start again"));
        }
        let wanted = match &record.account {
            AccountRef::Linked { account_id } => account_id.clone(),
            AccountRef::Home => {
                return Err(bad("this instance runs in the platform's own account"));
            }
        };
        let (c, secret) = client(env, &self.host).await?;
        let verifier = pending["verifier"].as_str().unwrap_or_default();
        let tokens = oauth::exchange(&c, &secret, &code, verifier, now_ms()).await?;
        let granted = oauth::granted_accounts(&tokens.access).await?;
        // An unbound grant may cover sibling accounts. Only an exclusive, installed link
        // reaches the explicit unlink revocation path.
        let (account_id, account_name) = match choose_account(wanted.as_deref(), &granted) {
            Ok(chosen) => chosen,
            // For a card, another account is kept pending all the same: its check names the
            // account Cloudflare granted, so the person is told to pick the shared one.
            Err(_) if card.is_some() && granted.len() == 1 => granted[0].clone(),
            Err(why) => return Err(bad(&why)),
        };
        let k = sealing_key(env).await?;
        let sealed = crypto::seal(&k, &serde_json::to_vec(&tokens)?, instance.as_bytes()).await?;
        let l = Link {
            instance: instance.into(),
            account_id: account_id.clone(),
            account_name: account_name.clone(),
            linked_by: pending["person"].as_str().unwrap_or_default().into(),
            linked_by_id: Some(person_id.into()),
            linked_ms: now_ms() as i64,
            expires_at_ms: tokens.expires_at_ms,
            scope: tokens.scope.clone(),
            sealed,
            refreshed_ms: None,
            failed: None,
        };
        if let Some(card) = card {
            let held = Pending {
                card: card.into(),
                previous: previous_digest,
                answered_ms: now_ms() as i64,
                link: l,
            };
            keep(
                env,
                &pending_key(instance),
                &serde_json::to_string(&held)?,
                PENDING_TTL_MS,
            )
            .await?;
            return Ok(format!(
                "Cloudflare answered for {account_name} ({account_id}). Nothing is changed yet: \
                 go back to the card on {instance} to check and approve the new link."
            ));
        }
        directory(
            env,
            "linked.save",
            json!({
                "value": serde_json::to_string(&l)?,
                "previous": previous, "version": record.version,
            }),
        )
        .await?;
        Ok(format!(
            "{instance} is linked to the Cloudflare account {account_name} ({account_id})."
        ))
    }

    /// The passkey-approved unlink of this instance's exact link.
    async fn unlink(
        &self,
        cx: &Context<'_>,
        w: &crate::console::write::Write<'_>,
    ) -> Result<Value> {
        let digest = w.change["link_digest"]
            .as_str()
            .ok_or_else(|| bad("the approved instance link is missing"))?;
        Ok(json!({
            "message": forget_matching(cx.env, &self.host, w.text(), Some(digest)).await?,
        }))
    }

    /// The approved relink of `instance` ([`RELINK`]): its pending link must pass every check of
    /// [`relink_checks`] now, and the link it replaces must be the one the person left from.
    /// Then it is saved as the callback saves a link (`linked.save` with the previous link),
    /// the pending one is dropped, and the old grant is revoked as unlink revokes it: only
    /// while the instance uses its account alone.
    async fn relink(
        &self,
        cx: &Context<'_>,
        w: &crate::console::write::Write<'_>,
    ) -> Result<Value> {
        let instance = w.text();
        let record = instances::one(cx.env, instance)
            .await?
            .ok_or_else(|| bad("no such instance"))?;
        let held = pending(cx.env, instance).await?.ok_or_else(|| {
            bad("Cloudflare has not answered for this card: Continue at Cloudflare first.")
        })?;
        let now = now_ms() as i64;
        crate::ingest::probe::refuse(&relink_checks(&record, Some(&held), now))?;
        let previous = saved_link(cx.env, instance).await?;
        if previous.as_deref().map(pigeon_core::oauth::hash) != held.previous {
            return Err(bad(
                "The instance's link changed since Cloudflare answered. Continue at Cloudflare again.",
            ));
        }
        let mut next = held.link.clone();
        next.linked_ms = now;
        directory(
            cx.env,
            "linked.save",
            json!({
                "value": serde_json::to_string(&next)?,
                "previous": previous, "version": record.version,
            }),
        )
        .await?;
        keep(cx.env, &pending_key(instance), "", 1).await?;
        let linked = format!(
            "{instance} is relinked to the Cloudflare account {} ({}).",
            next.account_name, next.account_id
        );
        let Some(old) = previous
            .as_deref()
            .map(serde_json::from_str::<Link>)
            .transpose()?
        else {
            return Ok(json!({ "message": linked }));
        };
        let usage = account_use(cx.env, instance, &old.account_id)
            .await
            .unwrap_or(AccountUse::Unknown);
        let kept = |usage| match usage {
            AccountUse::Shared => "The old grant was kept: other instances use the same account.",
            _ => "The old grant was kept: exclusive use of its account could not be confirmed.",
        };
        let then = if usage != AccountUse::Dedicated {
            kept(usage).to_string()
        } else {
            match revoke_grant(cx.env, &self.host, instance, &old).await {
                Ok(None) => "The old token was revoked.".to_string(),
                Ok(Some(usage)) => kept(usage).to_string(),
                Err(_) => "Cloudflare did not confirm revocation of the old token.".to_string(),
            }
        };
        Ok(json!({ "message": format!("{linked} {then}") }))
    }

    async fn serve(&self, cx: &Context<'_>, mut req: Request) -> Result<Response> {
        let path = req.path();
        if req.method() == Method::Get && path == "/linked/callback" {
            // route: OAuth
            let query = req.url()?.query().unwrap_or_default().to_string();
            let mut back = None;
            let answered = self.callback(cx.env, &query, &mut back).await;
            let headers = Headers::new();
            headers.set("Cache-Control", "no-store")?;
            // A relink card's answer links back to the card; the app's keeps its plain page.
            if let Some(url) = back {
                let text = match answered {
                    Ok(done) => done,
                    Err(e) => format!("Linking failed: {e}"),
                };
                headers.set("Content-Type", "text/html; charset=utf-8")?;
                return Ok(Response::ok(card_page(&text, &url))?.with_headers(headers));
            }
            let text = match answered {
                Ok(done) => format!("{done} You can close this page."),
                Err(e) => format!("Linking failed: {e}"),
            };
            headers.set("Content-Type", "text/plain; charset=utf-8")?;
            return Ok(Response::ok(text)?.with_headers(headers));
        }
        if req.method() != Method::Post {
            return Response::error("not found", 404);
        }
        let host = req.url()?.host_str().unwrap_or_default().to_string();
        let origin = req.headers().get("Origin")?;
        if !crate::console::session::same_origin(origin.as_deref(), &host) {
            return Response::error("forbidden", 403);
        }
        let Some(person) = crate::console::signed_person(cx.env, &req).await? else {
            return Response::error("sign in to the console first", 401);
        };
        let body: Value = req.json().await.unwrap_or(Value::Null);
        let answer = match path.as_str() {
            "/linked/begin" => self.begin(cx.env, &body, &person).await, // route: session
            _ => return Response::error("not found", 404),
        };
        let headers = Headers::new();
        headers.set("Cache-Control", "no-store")?;
        match answer {
            Ok(v) => Ok(Response::from_json(&v)?.with_headers(headers)),
            Err(e) => Ok(Response::from_json(&json!({ "error": e.to_string() }))?
                .with_status(400)
                .with_headers(headers)),
        }
    }
}

/// The callback's page for a relink card: what happened, and a link back to the card.
pub fn card_page(text: &str, url: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width\"><title>Cloudflare link</title>\
         <p>{}</p><p><a href=\"{}\">Back to the card</a></p>",
        esc(text),
        esc(url)
    )
}

/// A new 32-byte sealing key, base64url.
fn crypto_key() -> Result<String> {
    pigeon_core::webauthn::random()
}

impl Linked {
    /// `linked_check`: refreshes the link's access token when due (or when asked), then makes
    /// only GET calls with it: the account, and each zone the instance's record names. Answers
    /// what Cloudflare said, never a token.
    async fn check(&self, cx: &Context<'_>, args: &Value) -> Result<Value> {
        let id = arg(args, "instance")?;
        let instance = instances::one(cx.env, id)
            .await?
            .ok_or_else(|| bad(&format!("there is no instance {id}")))?;
        if args["refresh"].as_bool() == Some(true) {
            force_refresh_due(cx.env, id).await?;
        }
        let before = link(cx.env, id).await?.and_then(|l| l.refreshed_ms);
        let account = account_for(cx.env, &self.host, id).await?;
        let after = link(cx.env, id).await?;
        let token = account
            .bearer
            .as_deref()
            .ok_or_else(|| bad("the linked account has no access token"))?;
        let acct = call(
            token,
            Method::Get,
            &format!("/accounts/{}", account.id),
            None,
        )
        .await?;
        let mut zones = Vec::new();
        for z in &instance.zones {
            let path = format!("/zones?account.id={}&name={z}", account.id);
            let found = call(token, Method::Get, &path, None).await?;
            let first = found.as_array().and_then(|a| a.first()).cloned();
            zones.push(match first {
                Some(zone) => json!({
                    "name": z, "id": zone["id"], "status": zone["status"],
                    "name_servers": zone["name_servers"],
                }),
                None => json!({ "name": z, "found": false }),
            });
        }
        Ok(json!({
            "instance": id,
            "account": { "id": acct["id"], "name": acct["name"] },
            "zones": zones,
            "refreshed": after.as_ref().and_then(|l| l.refreshed_ms) != before,
            "access_expires_ms": after.as_ref().map(|l| l.expires_at_ms),
        }))
    }
}

/// Marks a link's access token as expired, so the next [`account_for`] refreshes it.
async fn force_refresh_due(env: &Env, instance: &str) -> Result<()> {
    let mut l = link(env, instance)
        .await?
        .ok_or_else(|| bad(&format!("instance {instance} is not linked")))?;
    let k = sealing_key(env).await?;
    let opened = crypto::open(&k, &l.sealed, instance.as_bytes()).await?;
    let mut tokens: Tokens = serde_json::from_slice(&opened)?;
    if tokens.refresh.is_none() {
        return Err(bad(
            "the link has no refresh token, so it cannot be refreshed: link it again",
        ));
    }
    tokens.expires_at_ms = 0.0;
    l.sealed = crypto::seal(&k, &serde_json::to_vec(&tokens)?, instance.as_bytes()).await?;
    keep(env, &key(instance), &serde_json::to_string(&l)?, KEPT_MS).await
}

impl Capability for Linked {
    fn name(&self) -> &'static str {
        "linked"
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        use pigeon_core::versions::{Component, Kind};
        vec![
            Component::began("linked", Kind::Capability),
            Component::began("linked.cloudflare", Kind::Connector),
        ]
    }

    fn footprint(&self) -> crate::Footprint {
        crate::Footprint {
            externals: vec![
                crate::External::new(
                    "Linked Cloudflare accounts",
                    "OAuth",
                    "other accounts linked to an instance with Cloudflare's OAuth consent",
                )
                .place("outside")
                .flows(
                    "API calls with each link's sealed OAuth token",
                    "OAuth consent returns to /linked/callback",
                ),
            ],
            ..crate::Footprint::default()
        }
    }

    fn tools(&self) -> Vec<Tool> {
        vec![
            Tool::bare(
                "linked_setup",
                "Register pigeon's OAuth client in the platform's own account, once, so a person \
                 can link another Cloudflare account from the console. Keeps the client secret \
                 and the sealing key in the Secrets Store; safe to run twice. When a capability's \
                 linked-account scope was added since, it updates the client's scopes instead; \
                 existing links must then be linked again to grant them.",
            ),
            Tool {
                name: "linked_check",
                description: "Check one instance's link against Cloudflare, read-only: refresh \
                              its access token if it is due (or now, with `refresh`), then read \
                              the linked account and the instance's zones with it. Never a token.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": { "type": "string", "description": "The instance's id, such as `incumbent-a`." },
                        "refresh": { "type": "boolean", "description": "Refresh the access token now, even if it is not due." }
                    },
                    "required": ["instance"]
                }),
            },
            Tool::bare(
                "linked_scopes",
                "Cloudflare's OAuth scope list, read-only: every scope a linked account could \
                 grant (id, name, category), and which of the data Worker's needs \
                 (docs/plans/data-worker.md) it offers. Writes nothing; touches no OAuth client \
                 and no link.",
            ),
            Tool::bare(
                "linked_status",
                "Each instance's link: the account, who linked it, when the access token \
                 expires, and whether refreshing failed. Never a token.",
            ),
        ]
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(async move {
            match tool {
                "linked_setup" => self.setup(cx).await,
                "linked_check" => self.check(cx, args).await,
                "linked_scopes" => {
                    // A short-lived token, as linked_setup's, used only to read the list.
                    let token = Scoped::open(
                        cx.account,
                        "oauth-scopes",
                        vec![Policy::new(Scope::Account, &["OAuth Client Write"])],
                    )
                    .await?;
                    let listed = call(token.value(), Method::Get, "/oauth/scopes", None).await;
                    let listed = token.finish(listed).await?;
                    let scopes: Vec<Value> = listed
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|s| json!({ "id": s["id"], "name": s["name"], "category": s["category"] }))
                        .collect();
                    Ok(json!({
                        "count": scopes.len(),
                        "data_needs": needs_found(&listed, &DATA_NEEDS),
                        "scopes": scopes,
                    }))
                }
                "linked_status" => {
                    let mut out = serde_json::Map::new();
                    for i in instances::all(cx.env).await? {
                        let l = link(cx.env, &i.id).await?;
                        out.insert(i.id.clone(), status(l.as_ref(), now_ms()));
                    }
                    Ok(Value::Object(out))
                }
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
            let instance = w.text();
            match w.action.id {
                UNLINK => {}
                RELINK => {
                    let record = instances::one(cx.env, instance)
                        .await?
                        .ok_or_else(|| bad("no such instance"))?;
                    if !matches!(record.account, AccountRef::Linked { .. }) {
                        return Err(bad(
                            "this instance runs in the platform's own account: there is nothing to link",
                        ));
                    }
                    let held = pending(cx.env, instance).await?;
                    let checks = relink_checks(&record, held.as_ref(), now_ms() as i64);
                    return Ok(json!({ "relink": checks }));
                }
                other => return Err(bad(&format!("linked makes no write `{other}`"))),
            }
            if unlink_digest(cx.env, instance).await?.as_deref() != w.change["link_digest"].as_str()
            {
                return Err(bad("the instance link changed; review unlink again"));
            }
            let link = link(cx.env, instance)
                .await?
                .ok_or_else(|| bad("this instance is already unlinked"))?;
            let usage = account_use(cx.env, instance, &link.account_id)
                .await
                .unwrap_or(AccountUse::Unknown);
            let effect = if usage == AccountUse::Dedicated {
                "Revoke the Cloudflare grant only if this instance still uses the account exclusively."
            } else {
                "Keep the Cloudflare grant if the account is shared or exclusive use cannot be confirmed."
            };
            Ok(json!({ "grant_effect": effect }))
        })
    }

    fn write_make<'a>(
        &'a self,
        cx: &'a Context<'a>,
        w: &'a crate::console::write::Write<'a>,
    ) -> Call<'a> {
        Box::pin(async move {
            match w.action.id {
                UNLINK => self.unlink(cx, w).await,
                RELINK => self.relink(cx, w).await,
                other => Err(bad(&format!("linked makes no write `{other}`"))),
            }
        })
    }

    /// `linked-relink` for a card: the pending link's checks ([`relink_checks`]). Unlink keeps
    /// the default.
    fn write_probe<'a>(
        &'a self,
        cx: &'a Context<'a>,
        w: &'a crate::console::write::Write<'a>,
    ) -> Call<'a> {
        Box::pin(async move {
            if w.action.id != RELINK {
                return Ok(crate::cards::probe_default(self.write_check(cx, w).await));
            }
            let instance = w.text();
            let Some(record) = instances::one(cx.env, instance).await? else {
                return Ok(crate::ingest::probe::answer(vec![
                    crate::cards::Check::new(
                        "instance",
                        "Instance",
                        crate::cards::Status::Fail,
                        format!("There is no instance {instance}."),
                    ),
                ]));
            };
            let held = pending(cx.env, instance).await?;
            Ok(crate::ingest::probe::answer(relink_checks(
                &record,
                held.as_ref(),
                now_ms() as i64,
            )))
        })
    }

    fn routes(&self) -> Vec<&'static str> {
        vec!["/linked/"]
    }

    fn fetch<'a>(&'a self, cx: &'a Context<'a>, req: Request) -> Serve<'a> {
        Box::pin(self.serve(cx, req))
    }
}
