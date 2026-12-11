//! Users: standard users, who are people, and service users, who are agents. A service user
//! can be linked to a standard user, to act for them; the person approves the link with a
//! passkey. A person is the platform's admin or a member ("platform roles", below); a service
//! user acting for a person has that person's role. Every user has a display name and nothing
//! else about them is kept.
//!
//! Users live in the `Directory`, a Durable Object with SQLite storage. A service user is an
//! Access service token, made a user the first time it calls.

use pigeon_core::Account;
use pigeon_core::access::Session;
use pigeon_core::approval;
use pigeon_core::durable::{self, Db, opt};
use pigeon_core::identity::{self, Expected};
use pigeon_core::mcp::Tool;

use crate::console::sections::Section;
use crate::console::write::Write;
use pigeon_core::webauthn::{CHALLENGE_TTL_MS, random};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::wasm_bindgen;
use worker::{DurableObject, Env, Error, Request, Response, Result, State, durable_object, js_sys};

use crate::{Call, Capability, Context, arg, to_value, unknown};

mod account_move;
mod sites_conversion;
mod sites_migration;
mod tenancy_secrets;

/// The Directory's binding, and the one object of it.
pub const BINDING: &str = "DIRECTORY";
const OBJECT: &str = "directory";

/// How long an enrolment link and a link request stay usable, in milliseconds.
const ENROL_TTL_MS: i64 = 15 * 60 * 1000;
const REQUEST_TTL_MS: i64 = 15 * 60 * 1000;

/// How long the Access issuer and audience are kept before they are looked up again.
const EXPECTED_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// A user.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct User {
    pub id: String,
    /// `standard` (a person) or `service` (an agent).
    pub kind: String,
    pub name: String,
    pub created_at: i64,
}

/// Who is calling: a user, and the standard user they act for when linked.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Caller {
    pub user: User,
    pub acting_for: Option<User>,
    /// The AI agent run this caller acts on behalf of, set when pigeon-ai-agents dispatches for a
    /// run; a label for audit lines, never used to decide anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

/// The run id as an audit label: up to 32 ASCII letters and digits, else dropped.
pub use pigeon_core::policy_file::run_label;

/// A passkey, as kept: its credential ID, uncompressed P-256 point (base64url) and counter.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Passkey {
    pub id: String,
    pub user_id: String,
    pub point: String,
    pub sign_count: i64,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// A request for a service user to act for a standard user.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LinkRequest {
    pub id: String,
    pub service_user_id: String,
    pub standard_user_id: String,
    pub expires_at: i64,
}

fn now() -> i64 {
    js_sys::Date::now() as i64
}

fn bad(why: &str) -> Error {
    Error::RustError(why.to_string())
}

// ---- the Directory ----

/// The Directory's schema, one statement per migration, applied in order and never edited.
#[doc(hidden)]
pub const MIGRATIONS: [&str; 27] = [
    "CREATE TABLE users (id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL)",
    "CREATE TABLE service_ids (access_client_id TEXT PRIMARY KEY, user_id TEXT NOT NULL)",
    "CREATE TABLE passkeys (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, point TEXT NOT NULL, sign_count INTEGER NOT NULL, name TEXT NOT NULL, created_at INTEGER NOT NULL, last_used_at INTEGER)",
    "CREATE TABLE links (service_user_id TEXT PRIMARY KEY, standard_user_id TEXT NOT NULL, approved_at INTEGER NOT NULL, approved_with TEXT NOT NULL)",
    "CREATE TABLE link_requests (id TEXT PRIMARY KEY, service_user_id TEXT NOT NULL, standard_user_id TEXT NOT NULL, expires_at INTEGER NOT NULL)",
    "CREATE TABLE challenges (id TEXT PRIMARY KEY, purpose TEXT NOT NULL, challenge TEXT NOT NULL, expires_at INTEGER NOT NULL)",
    "CREATE TABLE enrolments (code TEXT PRIMARY KEY, user_id TEXT NOT NULL, expires_at INTEGER NOT NULL)",
    "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL)",
    "CREATE TABLE oauth_clients (id TEXT PRIMARY KEY, name TEXT NOT NULL, redirect_uris TEXT NOT NULL, service_user_id TEXT NOT NULL, created_at INTEGER NOT NULL)",
    "CREATE TABLE oauth_requests (id TEXT PRIMARY KEY, client_id TEXT NOT NULL, redirect_uri TEXT NOT NULL, challenge TEXT NOT NULL, state TEXT, expires_at INTEGER NOT NULL)",
    "CREATE TABLE oauth_codes (hash TEXT PRIMARY KEY, client_id TEXT NOT NULL, redirect_uri TEXT NOT NULL, challenge TEXT NOT NULL, expires_at INTEGER NOT NULL)",
    "CREATE TABLE oauth_tokens (hash TEXT PRIMARY KEY, kind TEXT NOT NULL, client_id TEXT, service_user_id TEXT NOT NULL, expires_at INTEGER NOT NULL, created_at INTEGER NOT NULL)",
    "ALTER TABLE oauth_tokens ADD COLUMN label TEXT",
    "ALTER TABLE users ADD COLUMN avatar TEXT",
    "CREATE TABLE sessions (hash TEXT PRIMARY KEY, user_id TEXT NOT NULL, created_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE policy_decisions (seq INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL, target TEXT NOT NULL, decision TEXT NOT NULL, rule TEXT, reason TEXT NOT NULL)",
    // Approvals of single actions (`pigeon_core::approval`): the record as JSON, with the
    // columns it is looked up by.
    "CREATE TABLE approvals (id TEXT PRIMARY KEY, caller_id TEXT NOT NULL, digest TEXT NOT NULL, state TEXT NOT NULL, expires_ms INTEGER NOT NULL, record TEXT NOT NULL)",
    // AI agent runs' git grants (`run_grant`): the branch prefix they may push.
    "ALTER TABLE oauth_tokens ADD COLUMN scope TEXT",
    // iOS push registrations (docs/plans/ios.md, phase 6): one device token per app and client.
    "CREATE TABLE apns_devices (id TEXT PRIMARY KEY, app TEXT NOT NULL, person_id TEXT NOT NULL, service_user_id TEXT NOT NULL, token TEXT NOT NULL, environment TEXT NOT NULL, created_at INTEGER NOT NULL, last_ok_at INTEGER, last_error TEXT, UNIQUE(app, token))",
    "ALTER TABLE users ADD COLUMN site_scope TEXT",
    "ALTER TABLE enrolments ADD COLUMN site_scope TEXT",
    // Platform roles (docs/plans/capability-scoping.md, "Platform admin"): `admin` or null, a
    // member. The first person on the platform is its first admin.
    ROLE_COLUMN,
    FIRST_ADMIN,
    // Per-instance membership (docs/plans/membership.md): every person who exists now is owner
    // of every instance that exists now, so nobody loses access on deploy.
    crate::membership::MEMBERS_TABLE,
    crate::membership::MEMBERS_SEED,
    // Apps acting for a person (`crate::delegates`): an admin's override of which app a grant
    // belongs to. Empty on deploy; the roll-up is computed from the rows above.
    crate::delegates::ASSIGNMENTS_TABLE,
    // Time-bound approval delegation (docs/plans/approval-delegation.md): the grants the person
    // approved with their passkey, by the grant approval's id.
    GRANTS_TABLE,
];

/// Approval delegation grants (`pigeon_core::approval_grant::Grant`): the grant as JSON, with
/// the columns it is looked up and taken by. `uses_left` and `revoked_ms` are the truth.
#[doc(hidden)]
pub const GRANTS_TABLE: &str = "CREATE TABLE approval_grants (id TEXT PRIMARY KEY, person_id TEXT NOT NULL, grantee_id TEXT NOT NULL, tool TEXT NOT NULL, instance TEXT NOT NULL, expires_ms INTEGER NOT NULL, uses_left INTEGER NOT NULL, revoked_ms INTEGER, record TEXT NOT NULL)";

/// Takes one use of grant `?1` at time `?2`, atomically: only while it has a use left, is not
/// revoked and has not expired. It answers the uses left in exactly one row when it took one,
/// and no row otherwise.
pub const TAKE_SQL: &str = "UPDATE approval_grants SET uses_left = uses_left - 1 WHERE id = ? AND uses_left > 0 AND revoked_ms IS NULL AND expires_ms > ? RETURNING uses_left";

/// The users' platform role: `admin`, or null for a member.
#[doc(hidden)]
pub const ROLE_COLUMN: &str = "ALTER TABLE users ADD COLUMN role TEXT";

/// The platform's first person, the oldest standard user, becomes its first admin. Run once,
/// when the role column is added; a platform with no one yet gets its first admin from
/// `users_bootstrap`.
#[doc(hidden)]
pub const FIRST_ADMIN: &str = "UPDATE users SET role = 'admin' WHERE id = (SELECT id FROM users WHERE kind = 'standard' ORDER BY created_at, id LIMIT 1)";

/// A day, in milliseconds: how long an ended approval is kept.
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// How long an ended approval (used, denied, expired) is kept after it expired: 31 days, the
/// longest range the console's timeline shows.
pub const DECIDED_KEPT_MS: i64 = 31 * DAY_MS;

/// The `expires_ms` before which the approvals sweep forgets an ended approval. Pure.
pub fn approvals_forget_before(now_ms: i64) -> i64 {
    now_ms.saturating_sub(DECIDED_KEPT_MS)
}

// These reserved setting keys are ordered between the two prefix bounds.
const DELIVERY_PREFIX: &str = "github:delivery:";
const DELIVERY_END: &str = "github:delivery;";
const DELIVERY_TTL_MS: i64 = 7 * DAY_MS;
const DELIVERY_LIMIT: i64 = 10_000;

#[doc(hidden)]
pub const PRUNE_DELIVERIES: &str =
    "DELETE FROM settings WHERE key >= ? AND key < ? AND expires_at <= ?";

// SQLite materializes the SELECT before replacing any rows. The fingerprint and
// both publication rows are therefore committed together or all rolled back.
#[doc(hidden)]
pub const RECORD_DELIVERY: &str = "
WITH delivery AS MATERIALIZED (
    SELECT ? AS fingerprint, ? AS replay_until, ? AS publish_until,
           ? AS push_key, ? AS push, ? AS deploy_key, ? AS pending
    WHERE NOT EXISTS (SELECT 1 FROM settings WHERE key = ? AND expires_at > ?)
      AND (SELECT count(*) FROM settings WHERE key >= ? AND key < ? AND expires_at > ?) < ?
)
INSERT OR REPLACE INTO settings (key, value, expires_at)
    SELECT fingerprint, '', replay_until FROM delivery
    UNION ALL SELECT push_key, push, publish_until FROM delivery
    UNION ALL SELECT deploy_key, pending, publish_until FROM delivery WHERE pending IS NOT NULL
RETURNING key";

/// How many policy decisions the Directory keeps.
const POLICY_KEPT: i64 = 200;

/// Site visitor list, excluding other hostnames and all previous bindings of this hostname.
#[doc(hidden)]
pub const SITE_VISITORS_SQL: &str = "SELECT id, name,
    EXISTS(SELECT 1 FROM passkeys WHERE user_id = users.id) AS enrolled
    FROM users WHERE kind = ? AND site_scope = ? ORDER BY created_at, id";

/// The users, their passkeys and links: one Durable Object.
#[durable_object]
pub struct Directory {
    db: Db,
}

impl DurableObject for Directory {
    fn new(state: State, _env: Env) -> Self {
        let db = Db::open(&state, &MIGRATIONS).expect("the Directory's migrations apply");
        let directory = Self { db };
        directory.reshape_records();
        directory
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        durable::serve(req, async |op, args| self.handle(op, &args)).await
    }
}

/// The Directory's settings, as the record reshape's migration reads and keeps them.
impl crate::instances::layout::Settings for Directory {
    fn get(&self, key: &str) -> Option<(String, i64)> {
        #[derive(Deserialize)]
        struct Row {
            value: String,
            expires_at: i64,
        }
        let row: Option<Row> = self
            .db
            .row(
                "SELECT value, expires_at FROM settings WHERE key = ? AND expires_at > ?",
                vec![key.into(), now().into()],
            )
            .ok()
            .flatten();
        row.map(|r| (r.value, r.expires_at))
    }

    fn keep(&self, key: &str, value: &str, until: i64) {
        if let Err(e) = self.setting_keep(key, value, until) {
            worker::console_error!("record reshape: could not keep {key}: {e}");
        }
    }
}

impl Directory {
    /// The record reshape's migration (docs/plans/record-reshape.md), on every start: rewrites
    /// each stored instance record not yet in the new layout, with identical settings, and logs
    /// each one with its digest before and after. Once every record is rewritten it changes
    /// nothing.
    fn reshape_records(&self) {
        let run = crate::instances::layout::migrate(self, now());
        for m in &run.done {
            worker::console_log!("record reshape: {} {} -> {}", m.instance, m.before, m.after);
        }
        for (id, why) in &run.failed {
            worker::console_error!("record reshape: {id} left as it is: {why}");
        }
    }

    fn user(&self, id: &str) -> Result<Option<User>> {
        self.db
            .row("SELECT * FROM users WHERE id = ?", vec![id.into()])
    }

    fn create(&self, kind: &str, name: &str, site_scope: Option<&str>) -> Result<User> {
        let user = User {
            id: random()?[..22].to_string(),
            kind: kind.into(),
            name: name.into(),
            created_at: now(),
        };
        self.db.exec(
            "INSERT INTO users (id, kind, name, created_at, site_scope) VALUES (?, ?, ?, ?, ?)",
            vec![
                user.id.as_str().into(),
                kind.into(),
                name.into(),
                user.created_at.into(),
                site_scope.map_or(worker::SqlStorageValue::Null, Into::into),
            ],
        )?;
        Ok(user)
    }

    /// The ids of the platform's admins, oldest first.
    fn admins(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Row {
            id: String,
        }
        let rows: Vec<Row> = self.db.rows(
            "SELECT id FROM users WHERE kind = 'standard' AND role = ? ORDER BY created_at, id",
            vec![ADMIN.into()],
        )?;
        Ok(rows.into_iter().map(|r| r.id).collect())
    }

    /// How many people (standard users) there are.
    fn standard_count(&self) -> Result<i64> {
        #[derive(Deserialize)]
        struct N {
            n: i64,
        }
        let n: Option<N> = self.db.row(
            "SELECT COUNT(*) AS n FROM users WHERE kind = 'standard'",
            vec![],
        )?;
        Ok(n.map_or(0, |n| n.n))
    }

    /// The standard user `service_user_id` acts for.
    fn acting_for(&self, service_user_id: &str) -> Result<Option<User>> {
        self.db.row(
            "SELECT u.* FROM links l JOIN users u ON u.id = l.standard_user_id WHERE l.service_user_id = ?",
            vec![service_user_id.into()],
        )
    }

    /// The home instance's id, if there is one, and every instance's id, by membership key.
    fn instance_ids(&self, t: i64) -> Result<(Option<String>, Vec<String>)> {
        use crate::instances;
        let ids: Vec<String> = match self.setting_value(instances::INDEX, t)? {
            Some(text) => serde_json::from_str(&text)?,
            None => Vec::new(),
        };
        let mut home = None;
        for id in &ids {
            let record: Option<Value> = self
                .setting_value(&instances::key(id), t)?
                .and_then(|text| serde_json::from_str(&text).ok());
            if home.is_none() && record.is_some_and(|r| r["account"]["kind"] == "home") {
                home = Some(crate::membership::key(id).to_string());
            }
        }
        let keys = ids
            .iter()
            .map(|id| crate::membership::key(id).to_string())
            .collect();
        Ok((home, keys))
    }

    /// The owners of `instance` (a membership key), by id.
    fn owners(&self, instance: &str) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Row {
            person_id: String,
        }
        let rows: Vec<Row> = self.db.rows(
            "SELECT person_id FROM members WHERE instance = ? AND role = 'owner'",
            vec![instance.into()],
        )?;
        Ok(rows.into_iter().map(|r| r.person_id).collect())
    }

    /// How many rows `sql` (a `SELECT COUNT(*) AS n`) counts.
    fn count(&self, sql: &str, args: Vec<worker::SqlStorageValue>) -> Result<i64> {
        #[derive(Deserialize)]
        struct N {
            n: i64,
        }
        let n: Option<N> = self.db.row(sql, args)?;
        Ok(n.map_or(0, |n| n.n))
    }

    /// What removing the user `id` deletes ([`REMOVE_USER`]), at `t`: their passkeys, sessions,
    /// roles on instances (and those they are the last owner of), the apps acting for them,
    /// which are disconnected, and the tokens they hold. No key material.
    fn removal(&self, id: &str, t: i64) -> Result<Value> {
        let user = self.user(id)?.ok_or_else(|| bad("no such user"))?;
        let one = || vec![id.into()];
        let roles: Vec<Value> = self.db.rows(
            "SELECT instance, role FROM members WHERE person_id = ? ORDER BY instance",
            one(),
        )?;
        let mut last_owner_of = Vec::new();
        for r in &roles {
            let instance = r["instance"].as_str().unwrap_or_default();
            if r["role"] == "owner" && self.owners(instance)? == [id] {
                last_owner_of.push(instance.to_string());
            }
        }
        let apps: Vec<Value> = self.db.rows(
            "SELECT u.id AS id, u.name AS name, EXISTS (SELECT 1 FROM oauth_clients c WHERE c.service_user_id = u.id) AS oauth, (SELECT COUNT(*) FROM oauth_tokens o WHERE o.service_user_id = u.id AND o.kind != 'proxy' AND o.expires_at > ?) AS tokens FROM links l JOIN users u ON u.id = l.service_user_id WHERE l.standard_user_id = ? ORDER BY u.name",
            vec![t.into(), id.into()],
        )?;
        let apps: Vec<Value> = apps
            .into_iter()
            .map(|a| {
                // SQLite's integers may arrive as floats.
                let n = |k: &str| a[k].as_f64().unwrap_or(0.0) as i64;
                let kind = if n("oauth") > 0 { "app" } else { "service" };
                json!({ "id": a["id"], "name": a["name"], "kind": kind, "tokens": n("tokens") })
            })
            .collect();
        // The same apps, rolled up as the console shows them (`crate::delegates`).
        let grants: Vec<crate::delegates::Grant> = self
            .grants(t)?
            .into_iter()
            .filter(|g| g.person.as_deref() == Some(id))
            .collect();
        let app_groups: Vec<Value> = crate::delegates::group(&grants)
            .into_iter()
            .map(|a| {
                json!({
                    "app": a["app"], "label": a["label"], "clients": a["clients"],
                    "tokens": a["tokens"], "roles": a["roles"].as_array().map_or(0, Vec::len),
                })
            })
            .collect();
        Ok(json!({
            "user": user,
            "admin": self.admins()?.iter().any(|a| a == id),
            "passkeys": self.count("SELECT COUNT(*) AS n FROM passkeys WHERE user_id = ?", one())?,
            "sessions": self.count("SELECT COUNT(*) AS n FROM sessions WHERE user_id = ?", one())?,
            "tokens": self.count(
                "SELECT COUNT(*) AS n FROM oauth_tokens WHERE service_user_id = ? AND expires_at > ?",
                vec![id.into(), t.into()],
            )?,
            "roles": roles,
            "last_owner_of": last_owner_of,
            "apps": apps,
            "app_groups": app_groups,
        }))
    }

    /// Every service user as a grant ([`crate::delegates::GRANTS_SQL`]), at `t`.
    fn grants(&self, t: i64) -> Result<Vec<crate::delegates::Grant>> {
        let rows: Vec<Value> = self.db.rows(crate::delegates::GRANTS_SQL, vec![t.into()])?;
        Ok(rows.iter().map(crate::delegates::Grant::from_row).collect())
    }

    /// Disconnects the grant `id` ([`crate::delegates::DISCONNECT_GRANT`]).
    fn disconnect_grant(&self, id: &str) -> Result<()> {
        for q in crate::delegates::DISCONNECT_GRANT {
            self.db.exec(q, vec![id.into()])?;
        }
        Ok(())
    }

    /// Gives `person_id` `role` on `instance` unless they have a role there already.
    fn grant(&self, instance: &str, person_id: &str, role: &str) -> Result<()> {
        self.db.exec(
            "INSERT OR IGNORE INTO members (instance, person_id, role) VALUES (?, ?, ?)",
            vec![instance.into(), person_id.into(), role.into()],
        )?;
        Ok(())
    }

    /// Approvals matching `query`, which selects `record`.
    fn approvals_where(
        &self,
        query: &str,
        args: Vec<worker::SqlStorageValue>,
    ) -> Result<Vec<approval::Record>> {
        #[derive(Deserialize)]
        struct Row {
            record: String,
        }
        let rows: Vec<Row> = self.db.rows(query, args)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| serde_json::from_str(&r.record).ok())
            .collect())
    }

    /// A setting's value while it is kept.
    fn setting_value(&self, key: &str, t: i64) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Row {
            value: String,
        }
        let row: Option<Row> = self.db.row(
            "SELECT value FROM settings WHERE key = ? AND expires_at > ?",
            vec![key.into(), t.into()],
        )?;
        Ok(row.map(|r| r.value))
    }

    fn setting_keep(&self, key: &str, value: &str, until: i64) -> Result<()> {
        self.db.exec(
            "INSERT OR REPLACE INTO settings (key, value, expires_at) VALUES (?, ?, ?)",
            vec![key.into(), value.into(), until.into()],
        )?;
        Ok(())
    }

    fn linked_records(
        &self,
        time: i64,
    ) -> Result<Vec<(String, Option<crate::instances::record::Instance>)>> {
        use crate::instances;
        let Some(index) = self.setting_value(instances::INDEX, time)? else {
            return Err(bad("unable to verify the approved account population"));
        };
        serde_json::from_str::<Vec<String>>(&index)?
            .into_iter()
            .map(|id| {
                let record = self
                    .setting_value(&instances::key(&id), time)?
                    .and_then(|text| {
                        serde_json::from_str::<instances::record::Instance>(&text).ok()
                    })
                    .filter(|record| record.id == id);
                Ok((id, record))
            })
            .collect()
    }

    /// Also reads orphan links and old links whose records did not pin an account.
    fn linked_accounts(&self, time: i64) -> Result<Vec<(String, Option<String>)>> {
        #[derive(Deserialize)]
        struct Row {
            key: String,
            value: String,
        }
        let rows: Vec<Row> = self.db.rows(
            "SELECT key, value FROM settings WHERE key >= 'link:' AND key < 'link;' AND expires_at > ?",
            vec![time.into()],
        )?;
        Ok(rows
            .into_iter()
            .filter(|row| !row.value.is_empty())
            .map(|row| {
                let id = row.key.strip_prefix("link:").unwrap_or_default().to_owned();
                let account = serde_json::from_str::<crate::linked::Link>(&row.value)
                    .ok()
                    .filter(|link| link.instance == id && !link.account_id.is_empty())
                    .map(|link| link.account_id);
                (id, account)
            })
            .collect())
    }

    fn linked_group(
        &self,
        account: &str,
        time: i64,
    ) -> Result<Option<crate::instances::tenancy::Group>> {
        let group: Option<crate::instances::tenancy::Group> = self
            .setting_value(&crate::instances::tenancy::key(account), time)?
            .map(|value| serde_json::from_str(&value))
            .transpose()?;
        if group
            .as_ref()
            .is_some_and(|group| group.account_id != account)
        {
            return Err(bad("shared account ownership is inconsistent"));
        }
        Ok(group)
    }

    /// Used by unlink, metadata reads, and account admission.
    fn linked_account_usage(
        &self,
        instance: &str,
        account: &str,
        time: i64,
    ) -> Result<crate::linked::AccountUse> {
        self.classify_linked_account(instance, account, time, &self.linked_accounts(time)?)
    }

    fn classify_linked_account(
        &self,
        instance: &str,
        account: &str,
        time: i64,
        linked: &[(String, Option<String>)],
    ) -> Result<crate::linked::AccountUse> {
        use crate::instances::record::AccountRef;
        use crate::linked::AccountUse;
        if self.linked_group(account, time)?.is_some() {
            return Ok(AccountUse::Shared);
        }
        let records = self.linked_records(time)?;
        let mut approved = Vec::new();
        for (id, record) in records {
            let Some(record) = record else {
                approved.push((id, None));
                continue;
            };
            if let AccountRef::Linked {
                account_id: Some(bound),
            } = record.account
            {
                if record.shared_sites && bound == account {
                    return Ok(AccountUse::Shared);
                }
                approved.push((id, (!bound.is_empty()).then_some(bound)));
            }
        }
        Ok(crate::linked::sibling_account_use(
            instance, account, &approved, linked,
        ))
    }

    fn linked_active_apply(&self, account: &str, time: i64) -> Result<bool> {
        Ok(self
            .linked_group(account, time)?
            .is_some_and(|group| group.active.is_some()))
    }

    fn linked_save(&self, args: &Value, time: i64) -> Result<Value> {
        use crate::instances::{
            self,
            record::{AccountRef, Instance},
        };
        use crate::linked::{self, AccountUse, Link};
        let raw = args["value"]
            .as_str()
            .ok_or_else(|| bad("missing linked account"))?;
        let link: Link = serde_json::from_str(raw)?;
        let key = linked::key(&link.instance);
        let prior = self
            .setting_value(&key, time)?
            .filter(|text| !text.is_empty());
        if prior.as_deref() != args["previous"].as_str() {
            return Err(bad("the instance link changed; restart linking"));
        }
        let record: Instance = self
            .setting_value(&instances::key(&link.instance), time)?
            .map(|text| serde_json::from_str::<Instance>(&text))
            .transpose()?
            .filter(|record| {
                record.id == link.instance && args["version"].as_u64() == Some(record.version)
            })
            .ok_or_else(|| bad("the approved instance changed; restart linking"))?;
        match &record.account {
            AccountRef::Linked {
                account_id: Some(bound),
            } if bound == &link.account_id => {}
            AccountRef::Linked { account_id: None } if !record.shared_sites => {}
            _ => return Err(bad("the linked account differs from the approved instance")),
        }
        let account = &link.account_id;
        let group = self.linked_group(account, time)?;
        let active = group.as_ref().is_some_and(|group| group.active.is_some())
            || self
                .setting_value(
                    &instances::tenancy::conversion::dedicated_key(account),
                    time,
                )?
                .is_some()
            || self
                .setting_value(&linked::revoke_key(account), time)?
                .is_some_and(|value| !value.is_empty());
        if active {
            return Err(bad(
                "an account apply or unlink is active; restart linking when it finishes",
            ));
        }
        if let Some(prior) = prior {
            let old: Link = serde_json::from_str(&prior)?;
            if old.account_id != link.account_id
                && self.linked_active_apply(&old.account_id, time)?
            {
                return Err(bad("the existing link is in use by a shared account apply"));
            }
        }
        let allowed = if record.shared_sites {
            let records = self.linked_records(time)?;
            let mut siblings = Vec::new();
            for (id, sibling) in records {
                let sibling = sibling
                    .ok_or_else(|| bad("approved account ownership could not be confirmed"))?;
                if matches!(&sibling.account, AccountRef::Linked { account_id: Some(bound) } if bound == account)
                {
                    let approved = sibling.shared_sites
                        || group
                            .as_ref()
                            .is_some_and(|group| group.accepts_incumbent_sibling(&sibling));
                    siblings.push((id, approved));
                }
            }
            linked::shared_link_allowed(
                &link.instance,
                account,
                &siblings,
                &self.linked_accounts(time)?,
            )
        } else if let Some(group) = &group {
            group.is_incumbent(&record.id) && group.prepare(&record, &[]).is_ok()
        } else {
            let siblings = self
                .linked_accounts(time)?
                .into_iter()
                .filter(|(id, _)| id != &link.instance)
                .collect::<Vec<_>>();
            self.classify_linked_account(&link.instance, account, time, &siblings)?
                == AccountUse::Dedicated
        };
        if !allowed {
            return Err(bad(
                "this account has conflicting or unknown instance ownership",
            ));
        }
        self.setting_keep(&key, raw, time.saturating_add(linked::KEPT_MS))?;
        Ok(json!(true))
    }

    fn linked_forget(&self, instance: &str, previous: &str, time: i64) -> Result<Value> {
        use crate::linked;
        let key = linked::key(instance);
        if self.setting_value(&key, time)?.as_deref() != Some(previous) {
            return Ok(json!(false));
        }
        let link: linked::Link = serde_json::from_str(previous)?;
        if link.instance != instance || self.linked_active_apply(&link.account_id, time)? {
            return Ok(json!(false));
        }
        self.setting_keep(&key, "", time.saturating_add(1))?;
        Ok(json!(true))
    }

    fn linked_revoke_claim(
        &self,
        instance: &str,
        account: &str,
        lease: &str,
        time: i64,
    ) -> Result<Value> {
        use crate::linked::{self, AccountUse};
        let key = linked::revoke_key(account);
        let occupied = self
            .setting_value(&linked::key(instance), time)?
            .is_some_and(|value| !value.is_empty())
            || self
                .setting_value(&key, time)?
                .is_some_and(|value| !value.is_empty());
        if occupied || lease.is_empty() {
            return Ok(json!(AccountUse::Unknown));
        }
        let usage = self.linked_account_usage(instance, account, time)?;
        if usage == AccountUse::Dedicated {
            self.setting_keep(&key, lease, time.saturating_add(linked::REVOKE_LEASE_MS))?;
        }
        Ok(json!(usage))
    }

    fn droplet_history(&self, instance: &str, time: i64) -> Result<Vec<Value>> {
        use crate::digitalocean::health;
        let jobs = self
            .setting_value(&health::history_key(instance), time)?
            .map(|saved| serde_json::from_str(&saved))
            .transpose()?;
        if let Some(jobs) = jobs {
            return Ok(jobs);
        }
        // Bring forward the prior deployment's single job on the first read or write.
        let prior = self
            .setting_value(&health::job_key(instance), time)?
            .map(|saved| serde_json::from_str::<health::Job>(&saved))
            .transpose()?;
        Ok(prior
            .into_iter()
            .map(|job| job.public_with_events())
            .collect())
    }

    fn keep_droplet_job(&self, instance: &str, value: &str, time: i64) -> Result<()> {
        use crate::digitalocean::{self, health};
        let job: health::Job = serde_json::from_str(value)?;
        if job.instance != instance {
            return Err(bad("the Droplet job does not match the selected instance"));
        }
        let history = self.droplet_history(instance, time)?;
        let history = health::update_history(history, &job);
        // The object handles this synchronously. Commit the active job and its safe
        // projection in one SQL statement so a failed write advances neither.
        self.db.exec(
            "INSERT OR REPLACE INTO settings (key, value, expires_at) VALUES (?, ?, ?), (?, ?, ?)",
            vec![
                health::job_key(instance).as_str().into(),
                value.into(),
                (time + digitalocean::TOKEN_KEPT_MS).into(),
                health::history_key(instance).as_str().into(),
                serde_json::to_string(&history)?.as_str().into(),
                (time + health::HISTORY_TTL_MS).into(),
            ],
        )?;
        Ok(())
    }

    /// Applies approved instance draft `r`: the record it holds becomes the instance's next
    /// version, unless the instance moved on since the draft was made, which expires it.
    fn apply_draft(&self, r: &mut approval::Record, t: i64, person_id: &str) -> Result<()> {
        use crate::instances::{self, record::Instance};
        let base = r.payload["base_version"].as_u64().unwrap_or(0);
        let mut next: Instance = serde_json::from_value(r.payload["record"].clone())?;
        let key = instances::key(&next.id);
        let at = match self.setting_value(&key, t)? {
            Some(text) => match instances::rename::Stored::parse(&text)? {
                instances::rename::Stored::Record(r) => r.version,
                // R1: a renamed id's key holds its tombstone, which no draft replaces.
                instances::rename::Stored::Tombstone(to) => {
                    r.state = approval::State::Expired;
                    r.note = Some(format!(
                        "instance {} was renamed to {}",
                        next.id, to.renamed_to
                    ));
                    return Ok(());
                }
            },
            None => 0,
        };
        if approval::stale_draft(r, at, base) {
            return Ok(());
        }
        let mut ids: Vec<String> = match self.setting_value(instances::INDEX, t)? {
            Some(text) => serde_json::from_str(&text)?,
            None => Vec::new(),
        };
        // Checked again against what is stored now: one home instance, and an account kind
        // that never changes.
        let mut stored = Vec::new();
        for id in &ids {
            if let Some(text) = self.setting_value(&instances::key(id), t)? {
                stored.push(serde_json::from_str::<Instance>(&text)?);
            }
        }
        let incumbent = if let Some(current) = stored.iter().find(|record| record.id == next.id)
            && let Some(account) = instances::tenancy::linked_id(current)
            && let Some(group) = self.linked_group(account, t)?
            && group.is_incumbent(&current.id)
        {
            let problem = if self.admins()?.iter().any(|admin| admin == person_id)
                || self
                    .owners(crate::membership::key(&current.id))?
                    .iter()
                    .any(|owner| owner == person_id)
            {
                group.incumbent_edit(current, &next).err()
            } else {
                Some("An instance owner must approve incumbent record edits.".into())
            };
            if let Some(reason) = problem {
                r.state = approval::State::Expired;
                r.note = Some(reason);
                return Ok(());
            }
            true
        } else {
            false
        };
        let problems = instances::record::draft_problems(&next, &stored, incumbent);
        if !problems.is_empty() {
            r.state = approval::State::Expired;
            r.note = Some(problems.join(" "));
            return Ok(());
        }
        next.version = base + 1;
        let until = t.saturating_add(instances::KEPT_MS);
        self.setting_keep(&key, &serde_json::to_string(&next)?, until)?;
        if !ids.contains(&next.id) {
            ids.push(next.id.clone());
            ids.sort();
            self.setting_keep(instances::INDEX, &serde_json::to_string(&ids)?, until)?;
            // The person who approved a new instance is its first owner.
            self.grant(crate::membership::key(&next.id), person_id, "owner")?;
        }
        if incumbent {
            r.summary["incumbent_re_review"] = json!(true);
        }
        r.state = approval::State::Used;
        r.used_ms = Some(t);
        Ok(())
    }

    /// Makes approved delegation grant `r` (`approval_grant`), approved by `person_id`: checked
    /// again now, and only by an owner of its instance (or an admin). A grant that no longer
    /// holds expires its approval with the reason instead.
    fn apply_grant(&self, r: &mut approval::Record, t: i64, person_id: &str) -> Result<()> {
        use pigeon_core::approval_grant as ag;
        let checked = serde_json::from_value::<ag::Spec>(r.payload.clone())
            .map_err(|e| format!("the grant does not read: {e}"))
            .and_then(|spec| {
                ag::validate_spec(&spec, t)?;
                if approval::payload_digest(&r.kind, &r.subject, &r.payload) != r.digest
                    || r.subject != spec.instance
                {
                    return Err("the grant is not the one proposed".into());
                }
                if spec.grantee_id != r.caller_id {
                    return Err("the grant is not for the agent that asked".into());
                }
                Ok(spec)
            });
        let spec = match checked {
            Ok(spec) => spec,
            Err(why) => {
                r.state = approval::State::Expired;
                r.note = Some(format!("not granted: {why}"));
                return Ok(());
            }
        };
        let owner = self.admins()?.iter().any(|a| a == person_id)
            || self
                .owners(crate::membership::key(&spec.instance))?
                .iter()
                .any(|o| o == person_id);
        if !owner {
            r.state = approval::State::Expired;
            r.note = Some(format!(
                "not granted: only an owner of {} may delegate its approvals",
                spec.instance
            ));
            return Ok(());
        }
        let g = ag::Grant {
            id: r.id.clone(),
            person_id: person_id.to_string(),
            grantee_id: spec.grantee_id.clone(),
            grantee_name: r.summary["grantee"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            uses_left: spec.uses,
            spec,
            created_ms: t,
            revoked_ms: None,
            revoked_by: None,
            used: Vec::new(),
        };
        self.approval_grant_put(&g)?;
        r.state = approval::State::Used;
        r.used_ms = Some(t);
        Ok(())
    }

    fn approval_grant_put(&self, g: &pigeon_core::approval_grant::Grant) -> Result<()> {
        self.db.exec(
            "INSERT OR REPLACE INTO approval_grants (id, person_id, grantee_id, tool, instance, expires_ms, uses_left, revoked_ms, record) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                g.id.as_str().into(),
                g.person_id.as_str().into(),
                g.grantee_id.as_str().into(),
                g.spec.tool.as_str().into(),
                g.spec.instance.as_str().into(),
                g.spec.expires_ms.into(),
                i64::from(g.uses_left).into(),
                g.revoked_ms.map_or(worker::SqlStorageValue::Null, Into::into),
                serde_json::to_string(g)?.into(),
            ],
        )
    }

    /// Grants matching `query`, which selects `record`, `uses_left` and `revoked_ms`.
    fn approval_grants_where(
        &self,
        query: &str,
        args: Vec<worker::SqlStorageValue>,
    ) -> Result<Vec<pigeon_core::approval_grant::Grant>> {
        #[derive(Deserialize)]
        struct Row {
            record: String,
            uses_left: i64,
            revoked_ms: Option<i64>,
        }
        let rows: Vec<Row> = self.db.rows(query, args)?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let mut g: pigeon_core::approval_grant::Grant =
                    serde_json::from_str(&row.record).ok()?;
                g.uses_left = u8::try_from(row.uses_left.max(0)).unwrap_or(0);
                g.revoked_ms = g.revoked_ms.or(row.revoked_ms);
                Some(g)
            })
            .collect())
    }

    fn approval_grant_get(&self, id: &str) -> Result<Option<pigeon_core::approval_grant::Grant>> {
        Ok(self
            .approval_grants_where(
                "SELECT record, uses_left, revoked_ms FROM approval_grants WHERE id = ?",
                vec![id.into()],
            )?
            .pop())
    }

    /// The agent `caller_id` approves pending approval `id` under grant `grant_id`: checked,
    /// matched, and one use taken with [`TAKE_SQL`], all in this one call.
    fn approval_delegate(
        &self,
        id: &str,
        grant_id: &str,
        caller_id: &str,
        t: i64,
    ) -> Result<Value> {
        let refused = |why: String| Ok(json!({ "refused": why }));
        let Some(mut g) = self.approval_grant_get(grant_id)? else {
            return refused(format!("no grant {grant_id}"));
        };
        let Some(mut r) = self.approval_get(id)? else {
            return refused(approval::Refusal::NotFound(id.into()).to_string());
        };
        if let Err(why) =
            crate::grants::delegation_refusal(&r, &g, caller_id, t, crate::ingest::delegation_facts)
        {
            return refused(why);
        }
        // The person must still own the instance (or be an admin) when the grant is used: a
        // grant does not outlive the role that made it.
        let still_owner = self.admins()?.contains(&g.person_id)
            || self
                .owners(crate::membership::key(&g.spec.instance))?
                .contains(&g.person_id);
        if !still_owner {
            return refused(format!(
                "grant {} was made by someone who no longer owns {}",
                g.id, g.spec.instance
            ));
        }
        if let Err(why) = approval::delegate(&mut r, caller_id, &g.grantee_id, &g.id, t) {
            // A refusal may still have changed the record, such as expiring it.
            self.approval_put(&r)?;
            return refused(why.to_string());
        }
        #[derive(Deserialize)]
        struct Left {
            uses_left: i64,
        }
        let taken: Vec<Left> = self
            .db
            .rows(TAKE_SQL, vec![g.id.as_str().into(), t.into()])?;
        let [left] = taken.as_slice() else {
            return refused(format!("grant {} has no use left", g.id));
        };
        g.uses_left = u8::try_from(left.uses_left.max(0)).unwrap_or(0);
        g.used.push(r.id.clone());
        self.approval_grant_put(&g)?;
        self.approval_put(&r)?;
        Ok(json!({ "record": r, "grant": g }))
    }

    fn approval_get(&self, id: &str) -> Result<Option<approval::Record>> {
        Ok(self
            .approvals_where("SELECT record FROM approvals WHERE id = ?", vec![id.into()])?
            .pop())
    }

    fn approval_put(&self, r: &approval::Record) -> Result<()> {
        self.db.exec(
            "INSERT OR REPLACE INTO approvals (id, caller_id, digest, state, expires_ms, record) VALUES (?, ?, ?, ?, ?, ?)",
            vec![
                r.id.as_str().into(),
                r.caller_id.as_str().into(),
                r.digest.as_str().into(),
                r.state.name().into(),
                r.expires_ms.into(),
                serde_json::to_string(r)?.into(),
            ],
        )
    }

    /// Expires the open approvals past their time, answering them so each expiry is recorded
    /// once, and forgets ended ones [`DECIDED_KEPT_MS`] (31 days) after they expired, so the
    /// console's timeline can show a month of decided approvals.
    fn approvals_sweep(&self, now_ms: i64) -> Result<Vec<approval::Record>> {
        let mut stale = self.approvals_where(
            "SELECT record FROM approvals WHERE state IN ('pending', 'approved') AND expires_ms <= ?",
            vec![now_ms.into()],
        )?;
        for r in &mut stale {
            approval::expire(r, now_ms);
            self.approval_put(r)?;
        }
        self.db.exec(
            "DELETE FROM approvals WHERE state NOT IN ('pending', 'approved') AND expires_ms <= ?",
            vec![approvals_forget_before(now_ms).into()],
        )?;
        Ok(stale)
    }

    fn handle(&self, op: &str, a: &Value) -> Result<Value> {
        let s = |k: &str| a[k].as_str().unwrap_or_default();
        let t = now();
        Ok(match op {
            "users.list" => {
                let users: Vec<User> = self
                    .db
                    .rows("SELECT * FROM users ORDER BY created_at", vec![])?;
                let links: Vec<Value> = self.db.rows(
                    "SELECT service_user_id, standard_user_id, approved_at FROM links",
                    vec![],
                )?;
                #[derive(Deserialize, Serialize)]
                struct Count {
                    user_id: String,
                    passkeys: i64,
                }
                let counts: Vec<Count> = self.db.rows(
                    "SELECT user_id, COUNT(*) AS passkeys FROM passkeys GROUP BY user_id",
                    vec![],
                )?;
                json!({ "users": users, "links": links, "passkeys": counts })
            }
            // The raw rows `people` turns into the `users_people` answer; no key material.
            "users.people" => {
                let users: Vec<User> = self
                    .db
                    .rows("SELECT * FROM users ORDER BY created_at", vec![])?;
                let links: Vec<Value> = self.db.rows(
                    "SELECT service_user_id, standard_user_id FROM links",
                    vec![],
                )?;
                let passkeys: Vec<Value> = self.db.rows(
                    "SELECT id, user_id, name, created_at, last_used_at FROM passkeys ORDER BY created_at",
                    vec![],
                )?;
                let clients: Vec<Value> = self
                    .db
                    .rows("SELECT service_user_id FROM oauth_clients", vec![])?;
                let grants: Vec<Value> =
                    self.db.rows(crate::delegates::GRANTS_SQL, vec![t.into()])?;
                json!({ "users": users, "links": links, "passkeys": passkeys, "clients": clients, "admins": self.admins()?, "grants": grants })
            }
            "users.get" => to_value(self.user(s("id"))?),
            "users.site_visitors" => {
                let visitors: Vec<Value> = self.db.rows(
                    SITE_VISITORS_SQL,
                    vec![s("kind").into(), s("site_scope").into()],
                )?;
                to_value(visitors)
            }
            "users.site_scope" => {
                #[derive(Deserialize)]
                struct SiteScope {
                    site_scope: Option<String>,
                }
                let row: Option<SiteScope> = self.db.row(
                    "SELECT site_scope FROM users WHERE id = ?",
                    vec![s("id").into()],
                )?;
                to_value(row.and_then(|row| row.site_scope))
            }
            "users.create" => {
                let site_host = s("kind")
                    .strip_prefix("site:")
                    .is_some_and(crate::instances::record::dns_name);
                if !site_host && !matches!(s("kind"), "standard" | "service") {
                    return Err(bad(
                        "a user is standard, service, or site:{host} for a valid hostname",
                    ));
                }
                let scope = a["site_scope"].as_str();
                if site_host != scope.is_some() {
                    return Err(bad("only site users need an approved site binding"));
                }
                // Only the platform's first person is made an admin as they are created; every
                // later admin is made by an admin (`users.set_admin`).
                let admin = a["admin"].as_bool() == Some(true);
                if admin && (s("kind") != "standard" || self.standard_count()? > 0) {
                    return Err(bad(
                        "only the platform's first person is an admin from the start",
                    ));
                }
                let user = self.create(s("kind"), s("name"), scope)?;
                if admin {
                    self.db.exec(
                        "UPDATE users SET role = ? WHERE id = ?",
                        vec![ADMIN.into(), user.id.as_str().into()],
                    )?;
                }
                to_value(user)
            }
            // What removing a user deletes, without deleting it: `users_remove_preview` and the
            // console's `user-remove` dialog.
            "users.removal" => self.removal(s("id"), t)?,
            // Removes a user and all that is theirs (`REMOVE_USER`). The last admin stays, and so
            // does an instance's last owner while the platform would have no admin after
            // (`membership::member_change`); both are checked here, in the call that deletes.
            // With `person: true` (the console), only a person is removed. Who asks is checked
            // before ([`person_removal`]).
            "users.remove" => {
                let user = self.user(s("id"))?.ok_or_else(|| bad("no such user"))?;
                if a["person"].as_bool() == Some(true) && user.kind != "standard" {
                    return Err(bad("no such person"));
                }
                let id = user.id.as_str();
                let admins = self.admins()?;
                if admins.len() <= 1 && admins.iter().any(|a| a == id) {
                    return Err(bad(LAST_ADMIN));
                }
                let left = admins.iter().filter(|a| *a != id).count();
                let deleted = self.removal(id, t)?;
                for instance in deleted["last_owner_of"].as_array().into_iter().flatten() {
                    let instance = instance.as_str().unwrap_or_default();
                    crate::membership::member_change(&self.owners(instance)?, left, id, None)
                        .map_err(|e| bad(&e))?;
                }
                for q in REMOVE_USER {
                    let args = vec![id.into(); q.matches('?').count()];
                    self.db.exec(q, args)?;
                }
                json!({ "removed": user, "deleted": deleted })
            }
            // Per-instance membership (crate::membership).
            "members.access" => {
                #[derive(Deserialize)]
                struct Row {
                    instance: String,
                    role: String,
                }
                let id = s("person_id");
                let rows: Vec<Row> = self.db.rows(
                    "SELECT instance, role FROM members WHERE person_id = ?",
                    vec![id.into()],
                )?;
                let roles: serde_json::Map<String, Value> = rows
                    .into_iter()
                    .map(|r| (r.instance, json!(r.role)))
                    .collect();
                let (home, instances) = self.instance_ids(t)?;
                json!({
                    "person": id, "admin": self.admins()?.iter().any(|a| a == id),
                    "roles": roles, "home": home, "instances": instances,
                })
            }
            "members.list" => {
                let instance = crate::membership::key(s("instance"));
                let members: Vec<Value> = self.db.rows(
                    "SELECT u.id, u.name, m.role FROM members m JOIN users u ON u.id = m.person_id WHERE m.instance = ? AND u.kind = 'standard' ORDER BY u.created_at, u.id",
                    vec![instance.into()],
                )?;
                let admins: Vec<Value> = self.db.rows(
                    "SELECT id, name FROM users WHERE kind = 'standard' AND role = ? ORDER BY created_at, id",
                    vec![ADMIN.into()],
                )?;
                json!({ "instance": instance, "members": members, "admins": admins })
            }
            "members.all" => {
                let rows: Vec<Value> = self.db.rows(
                    "SELECT instance, person_id, role FROM members ORDER BY instance, person_id",
                    vec![],
                )?;
                json!(rows)
            }
            // Sets a person's role on an instance, or removes them (`role` null); the last
            // owner stays one unless the platform has an admin. Who asks is checked before.
            "members.set" => {
                let instance = crate::membership::key(s("instance")).to_string();
                if !self.instance_ids(t)?.1.contains(&instance) {
                    return Err(bad(&format!("no instance `{instance}`")));
                }
                let user = self
                    .user(s("person_id"))?
                    .filter(|u| u.kind == "standard")
                    .ok_or_else(|| bad("no such person"))?;
                let role = match a["role"].as_str() {
                    None => None,
                    Some(r) => Some(
                        crate::membership::Role::parse(r)
                            .ok_or_else(|| bad("the role is owner, operator or viewer"))?,
                    ),
                };
                crate::membership::member_change(
                    &self.owners(&instance)?,
                    self.admins()?.len(),
                    &user.id,
                    role,
                )
                .map_err(|e| bad(&e))?;
                match role {
                    Some(r) => self.db.exec(
                        "INSERT OR REPLACE INTO members (instance, person_id, role) VALUES (?, ?, ?)",
                        vec![instance.as_str().into(), user.id.as_str().into(), r.name().into()],
                    )?,
                    None => self.db.exec(
                        "DELETE FROM members WHERE instance = ? AND person_id = ?",
                        vec![instance.as_str().into(), user.id.as_str().into()],
                    )?,
                };
                json!({
                    "instance": instance, "id": user.id, "name": user.name,
                    "role": role.map(|r| r.name()),
                })
            }
            // Gives a person a role where they have none: `instance` null is the home instance.
            "members.grant" => {
                let instance = match a["instance"].as_str() {
                    Some(id) => Some(crate::membership::key(id).to_string()),
                    None => self.instance_ids(t)?.0,
                };
                let role = crate::membership::Role::parse(s("role"))
                    .ok_or_else(|| bad("the role is owner, operator or viewer"))?;
                if let Some(instance) = &instance {
                    self.grant(instance, s("person_id"), role.name())?;
                }
                json!({ "instance": instance })
            }
            // A retired instance's members go with it.
            "members.forget" => {
                self.db.exec(
                    "DELETE FROM members WHERE instance = ?",
                    vec![crate::membership::key(s("instance")).into()],
                )?;
                json!({ "ok": true })
            }
            "users.admins" => to_value(self.admins()?),
            // Makes a person an admin, or a member; the last admin stays one.
            "users.set_admin" => {
                let user = self
                    .user(s("id"))?
                    .filter(|u| u.kind == "standard")
                    .ok_or_else(|| bad("no such person"))?;
                let make = a["admin"]
                    .as_bool()
                    .ok_or_else(|| bad("admin is true or false"))?;
                let admins = self.admins()?;
                role_change(&admins, &user.id, make)?;
                self.db.exec(
                    "UPDATE users SET role = ? WHERE id = ?",
                    vec![
                        if make {
                            ADMIN.into()
                        } else {
                            worker::SqlStorageValue::Null
                        },
                        user.id.as_str().into(),
                    ],
                )?;
                json!({ "id": user.id, "name": user.name, "admin": make })
            }
            "users.rename" => {
                self.db.exec(
                    "UPDATE users SET name = ? WHERE id = ?",
                    vec![s("name").into(), s("id").into()],
                )?;
                to_value(self.user(s("id"))?)
            }
            "session.create" => {
                self.user(s("user_id"))?
                    .filter(|u| u.kind == "standard")
                    .ok_or_else(|| bad("only a person has a console session"))?;
                self.db.exec(
                    "INSERT INTO sessions (hash, user_id, created_at, last_seen_at) VALUES (?, ?, ?, ?)",
                    vec![s("hash").into(), s("user_id").into(), t.into(), t.into()],
                )?;
                json!({ "created_at": t })
            }
            // A stale session is removed when it is looked up; a fresh one is seen now.
            "session.get" => {
                #[derive(Deserialize)]
                struct Row {
                    user_id: String,
                    created_at: i64,
                    last_seen_at: i64,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT user_id, created_at, last_seen_at FROM sessions WHERE hash = ?",
                    vec![s("hash").into()],
                )?;
                let Some(row) = row else {
                    return Ok(Value::Null);
                };
                let user = self.user(&row.user_id)?.filter(|u| u.kind == "standard");
                if user.is_none()
                    || !crate::console::session::fresh(row.created_at, row.last_seen_at, t)
                {
                    self.db.exec(
                        "DELETE FROM sessions WHERE hash = ?",
                        vec![s("hash").into()],
                    )?;
                    return Ok(Value::Null);
                }
                self.db.exec(
                    "UPDATE sessions SET last_seen_at = ? WHERE hash = ?",
                    vec![t.into(), s("hash").into()],
                )?;
                json!({ "user": user, "created_at": row.created_at, "last_seen_at": t })
            }
            "people.list" => {
                let people: Vec<Value> = self.db.rows(
                    "SELECT id, name, created_at, avatar, role FROM users WHERE kind = 'standard' ORDER BY created_at",
                    vec![],
                )?;
                let passkeys: Vec<Value> = self.db.rows(
                    "SELECT id, user_id, name, created_at, last_used_at FROM passkeys ORDER BY created_at",
                    vec![],
                )?;
                let apps: Vec<Value> = self.db.rows(
                    "SELECT u.id AS id, u.name AS name, l.standard_user_id AS person, l.approved_at AS linked_at, (SELECT COUNT(*) FROM oauth_tokens o WHERE o.service_user_id = u.id AND o.kind != 'proxy' AND o.expires_at > ?) AS tokens FROM users u LEFT JOIN links l ON l.service_user_id = u.id WHERE u.kind = 'service' ORDER BY u.name",
                    vec![t.into()],
                )?;
                let grants: Vec<Value> =
                    self.db.rows(crate::delegates::GRANTS_SQL, vec![t.into()])?;
                json!({ "people": people, "passkeys": passkeys, "apps": apps, "grants": grants })
            }
            // An app's own tokens go and its link goes; proxy credentials a person issued stay.
            "app.disconnect" => {
                let app = self
                    .user(s("id"))?
                    .filter(|u| u.kind == "service")
                    .ok_or_else(|| bad("no such app"))?;
                self.disconnect_grant(&app.id)?;
                json!({ "name": app.name })
            }
            // Every grant of one app for one person, as the console's dialog listed them
            // (`members`): the app is the one grant `id` belongs to now, and only those of
            // `members` still in it go, so a client that joined since is left alone.
            "app.disconnect_app" => {
                let apps = crate::delegates::group(&self.grants(t)?);
                let app =
                    crate::delegates::app_with(&apps, s("id")).ok_or_else(|| bad("no such app"))?;
                let asked: Vec<String> = a["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect();
                let gone = crate::delegates::still_members(app, &asked);
                if gone.is_empty() {
                    return Err(bad("this app changed since it was shown; look again"));
                }
                for id in &gone {
                    self.disconnect_grant(id)?;
                }
                json!({ "label": app["label"], "person": app["person"], "disconnected": gone })
            }
            // Every grant, and the same rolled up into apps (`crate::delegates`).
            "apps.grants" => {
                let rows: Vec<Value> =
                    self.db.rows(crate::delegates::GRANTS_SQL, vec![t.into()])?;
                json!(rows)
            }
            // An approved clean-up plan (`apps_cleanup_apply`): removes grants as removing a
            // user does ([`REMOVE_USER`]) and sets overrides. Only service users; checked here,
            // in the call that deletes.
            "apps.cleanup" => {
                let mut removed = Vec::new();
                for id in a["remove"].as_array().into_iter().flatten() {
                    let id = id.as_str().unwrap_or_default();
                    let user = self
                        .user(id)?
                        .filter(|u| u.kind == "service")
                        .ok_or_else(|| bad(&format!("no app acting through `{id}`")))?;
                    for q in REMOVE_USER {
                        let args = vec![user.id.as_str().into(); q.matches('?').count()];
                        self.db.exec(q, args)?;
                    }
                    removed.push(user.id);
                }
                let mut assigned = Vec::new();
                for x in a["assign"].as_array().into_iter().flatten() {
                    let (id, app) = (
                        x["id"].as_str().unwrap_or_default(),
                        x["app"].as_str().unwrap_or_default(),
                    );
                    if !crate::delegates::override_allowed(app) {
                        return Err(bad(&format!("`{app}` is not an app")));
                    }
                    self.user(id)?
                        .filter(|u| u.kind == "service")
                        .ok_or_else(|| bad(&format!("no app acting through `{id}`")))?;
                    self.db.exec(
                        crate::delegates::ASSIGN,
                        vec![id.into(), app.into(), t.into(), s("set_by").into()],
                    )?;
                    assigned.push(json!({ "id": id, "app": app }));
                }
                json!({ "removed": removed, "assigned": assigned })
            }
            // One row per (app, client); a token that moves to another client moves its row.
            "apns.register" => {
                let id = format!("{}:{}", s("app"), s("service_user_id"));
                self.db.exec(
                    "DELETE FROM apns_devices WHERE app = ? AND (service_user_id = ? OR token = ?)",
                    vec![
                        s("app").into(),
                        s("service_user_id").into(),
                        s("token").into(),
                    ],
                )?;
                self.db.exec(
                    "INSERT INTO apns_devices (id, app, person_id, service_user_id, token, environment, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    vec![
                        id.into(),
                        s("app").into(),
                        s("person_id").into(),
                        s("service_user_id").into(),
                        s("token").into(),
                        s("environment").into(),
                        t.into(),
                    ],
                )?;
                json!({ "ok": true })
            }
            "apns.unregister" => {
                self.db.exec(
                    "DELETE FROM apns_devices WHERE app = ? AND service_user_id = ?",
                    vec![s("app").into(), s("service_user_id").into()],
                )?;
                json!({ "ok": true })
            }
            // A push went out: record the time and clear the last error. Answers no token.
            "apns.ok" => {
                self.db.exec(
                    "UPDATE apns_devices SET last_ok_at = ?, last_error = NULL WHERE id = ?",
                    vec![t.into(), s("id").into()],
                )?;
                json!({ "ok": true })
            }
            // Drops one row by id: APNs said its token is wrong or gone.
            "apns.forget" => {
                self.db.exec(
                    "DELETE FROM apns_devices WHERE id = ?",
                    vec![s("id").into()],
                )?;
                json!({ "ok": true })
            }
            // Records APNs's reason text on a row. Never a token.
            "apns.mark" => {
                self.db.exec(
                    "UPDATE apns_devices SET last_error = ? WHERE id = ?",
                    vec![s("error").into(), s("id").into()],
                )?;
                json!({ "ok": true })
            }
            // The rows of an app, for one person when `person_id` is given. Holds tokens: only
            // the Worker reads this, and no tool answers it as is.
            "apns.devices" => {
                let rows: Vec<Value> = if s("person_id").is_empty() {
                    self.db.rows(
                        "SELECT id, app, person_id, service_user_id, token, environment, created_at, last_ok_at, last_error FROM apns_devices WHERE app = ? ORDER BY created_at",
                        vec![s("app").into()],
                    )?
                } else {
                    self.db.rows(
                        "SELECT id, app, person_id, service_user_id, token, environment, created_at, last_ok_at, last_error FROM apns_devices WHERE app = ? AND person_id = ? ORDER BY created_at",
                        vec![s("app").into(), s("person_id").into()],
                    )?
                };
                json!(rows)
            }
            "session.remove" => {
                self.db.exec(
                    "DELETE FROM sessions WHERE hash = ?",
                    vec![s("hash").into()],
                )?;
                json!({ "ok": true })
            }
            "users.standard_count" => json!(self.standard_count()?),
            "service.find" => {
                #[derive(Deserialize)]
                struct Row {
                    user_id: String,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT user_id FROM service_ids WHERE access_client_id = ?",
                    vec![s("access_client_id").into()],
                )?;
                match row
                    .and_then(|r| self.user(&r.user_id).transpose())
                    .transpose()?
                {
                    Some(user) => to_value(Caller {
                        acting_for: self.acting_for(&user.id)?,
                        run: None,
                        user,
                    }),
                    None => Value::Null,
                }
            }
            "service.add" => {
                let user = self.create("service", s("name"), None)?;
                self.db.exec(
                    "INSERT INTO service_ids (access_client_id, user_id) VALUES (?, ?)",
                    vec![s("access_client_id").into(), user.id.as_str().into()],
                )?;
                to_value(Caller {
                    user,
                    acting_for: None,
                    run: None,
                })
            }
            "enrol.create" => {
                let code = random()?;
                self.db.exec(
                    "INSERT INTO enrolments (code, user_id, expires_at, site_scope) VALUES (?, ?, ?, ?)",
                    vec![
                        code.as_str().into(),
                        s("user_id").into(),
                        (t + ENROL_TTL_MS).into(),
                        a["site_scope"].as_str().map_or(worker::SqlStorageValue::Null, Into::into),
                    ],
                )?;
                json!(code)
            }
            "enrol.peek" | "enrol.take" => {
                #[derive(Deserialize)]
                struct Row {
                    user_id: String,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT user_id FROM enrolments WHERE code = ? AND expires_at > ? AND site_scope IS ?",
                    vec![s("code").into(), t.into(), a["site_scope"].as_str().map_or(worker::SqlStorageValue::Null, Into::into)],
                )?;
                let row = row.ok_or_else(|| bad("this enrolment link is used or has expired"))?;
                if op == "enrol.take" {
                    self.db.exec(
                        "DELETE FROM enrolments WHERE code = ?",
                        vec![s("code").into()],
                    )?;
                }
                to_value(self.user(&row.user_id)?)
            }
            "challenge.create" => {
                let (id, challenge) = (random()?, random()?);
                self.db.exec(
                    "INSERT INTO challenges (id, purpose, challenge, expires_at) VALUES (?, ?, ?, ?)",
                    vec![
                        id.as_str().into(),
                        s("purpose").into(),
                        challenge.as_str().into(),
                        (t + CHALLENGE_TTL_MS).into(),
                    ],
                )?;
                json!({ "id": id, "challenge": challenge })
            }
            "challenge.take" => {
                #[derive(Deserialize)]
                struct Row {
                    purpose: String,
                    challenge: String,
                    expires_at: i64,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT purpose, challenge, expires_at FROM challenges WHERE id = ?",
                    vec![s("id").into()],
                )?;
                // Gone once asked for, answered or not: each challenge is used once.
                self.db.exec(
                    "DELETE FROM challenges WHERE id = ? OR expires_at <= ?",
                    vec![s("id").into(), t.into()],
                )?;
                let mut stored = row.map(|r| crate::console::write::Stored {
                    purpose: r.purpose,
                    challenge: r.challenge,
                    expires_ms: r.expires_at,
                });
                json!(crate::console::write::redeem(&mut stored, s("purpose"), t).map_err(bad)?)
            }
            "passkey.add" => {
                self.db.exec(
                    "INSERT INTO passkeys (id, user_id, point, sign_count, name, created_at) VALUES (?, ?, ?, ?, ?, ?)",
                    vec![
                        s("id").into(),
                        s("user_id").into(),
                        s("point").into(),
                        a["sign_count"].as_i64().unwrap_or(0).into(),
                        s("name").into(),
                        t.into(),
                    ],
                )?;
                Value::Null
            }
            "passkey.get" => to_value(
                self.db
                    .row::<Passkey>("SELECT * FROM passkeys WHERE id = ?", vec![s("id").into()])?,
            ),
            "passkey.touch" => {
                self.db.exec(
                    "UPDATE passkeys SET sign_count = ?, last_used_at = ? WHERE id = ?",
                    vec![
                        a["sign_count"].as_i64().unwrap_or(0).into(),
                        t.into(),
                        s("id").into(),
                    ],
                )?;
                Value::Null
            }
            "passkey.list" => {
                let user = a["user_id"].as_str();
                let rows: Vec<Passkey> = self.db.rows(
                    "SELECT * FROM passkeys WHERE ? IS NULL OR user_id = ? ORDER BY created_at",
                    vec![opt(user), opt(user)],
                )?;
                to_value(rows)
            }
            // Whose a passkey is and how many they have, to decide who may remove it.
            "passkey.owner" => {
                let key: Passkey = self
                    .db
                    .row("SELECT * FROM passkeys WHERE id = ?", vec![s("id").into()])?
                    .ok_or_else(|| bad("no such passkey"))?;
                let theirs: Vec<Passkey> = self.db.rows(
                    "SELECT * FROM passkeys WHERE user_id = ?",
                    vec![key.user_id.as_str().into()],
                )?;
                json!({ "id": key.id, "user_id": key.user_id, "keys": theirs.len() })
            }
            "passkey.remove" => {
                let key: Passkey = self
                    .db
                    .row("SELECT * FROM passkeys WHERE id = ?", vec![s("id").into()])?
                    .ok_or_else(|| bad("no such passkey"))?;
                let theirs: Vec<Passkey> = self.db.rows(
                    "SELECT * FROM passkeys WHERE user_id = ?",
                    vec![key.user_id.as_str().into()],
                )?;
                if theirs.len() <= 1 {
                    return Err(bad(LAST_PASSKEY));
                }
                self.db
                    .exec("DELETE FROM passkeys WHERE id = ?", vec![s("id").into()])?;
                json!({ "removed": key.id })
            }
            "link.request" => {
                let id = random()?;
                self.db.exec(
                    "INSERT INTO link_requests (id, service_user_id, standard_user_id, expires_at) VALUES (?, ?, ?, ?)",
                    vec![
                        id.as_str().into(),
                        s("service_user_id").into(),
                        s("standard_user_id").into(),
                        (t + REQUEST_TTL_MS).into(),
                    ],
                )?;
                json!(id)
            }
            "link.request_get" => {
                let r: LinkRequest = self
                    .db
                    .row(
                        "SELECT * FROM link_requests WHERE id = ? AND expires_at > ?",
                        vec![s("id").into(), t.into()],
                    )?
                    .ok_or_else(|| bad("this link request is used or has expired"))?;
                json!({
                    "request": r,
                    "service": self.user(&r.service_user_id)?,
                    "standard": self.user(&r.standard_user_id)?,
                })
            }
            "link.approve" => {
                let r: LinkRequest = self
                    .db
                    .row(
                        "SELECT * FROM link_requests WHERE id = ? AND expires_at > ?",
                        vec![s("id").into(), t.into()],
                    )?
                    .ok_or_else(|| bad("this link request is used or has expired"))?;
                self.db.exec(
                    "INSERT OR REPLACE INTO links (service_user_id, standard_user_id, approved_at, approved_with) VALUES (?, ?, ?, ?)",
                    vec![
                        r.service_user_id.as_str().into(),
                        r.standard_user_id.as_str().into(),
                        t.into(),
                        s("passkey_id").into(),
                    ],
                )?;
                self.db.exec(
                    "DELETE FROM link_requests WHERE id = ?",
                    vec![s("id").into()],
                )?;
                to_value(r)
            }
            "link.remove" => {
                self.db.exec(
                    "DELETE FROM links WHERE service_user_id = ?",
                    vec![s("service_user_id").into()],
                )?;
                Value::Null
            }
            "policy.log" => {
                self.db.exec(
                    "INSERT INTO policy_decisions (at_ms, actor, action, target, decision, rule, reason) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    vec![
                        t.into(),
                        s("actor").into(),
                        s("action").into(),
                        s("target").into(),
                        s("decision").into(),
                        opt(a["rule"].as_str()),
                        s("reason").into(),
                    ],
                )?;
                self.db.exec(
                    "DELETE FROM policy_decisions WHERE seq <= (SELECT MAX(seq) FROM policy_decisions) - ?",
                    vec![POLICY_KEPT.into()],
                )?;
                Value::Null
            }
            "policy.recent" => {
                #[derive(Serialize, Deserialize)]
                struct Decision {
                    at_ms: i64,
                    actor: String,
                    action: String,
                    target: String,
                    decision: String,
                    rule: Option<String>,
                    reason: String,
                }
                let rows: Vec<Decision> = self.db.rows(
                    "SELECT at_ms, actor, action, target, decision, rule, reason FROM policy_decisions ORDER BY seq DESC LIMIT ?",
                    vec![a["limit"].as_i64().unwrap_or(10).clamp(1, POLICY_KEPT).into()],
                )?;
                to_value(rows)
            }
            "github.delivery" => {
                let instance = s("instance");
                let fingerprint = s("fingerprint");
                let push = a["push"]
                    .as_str()
                    .ok_or_else(|| bad("expected GitHub push"))?;
                if instance.is_empty()
                    || fingerprint.len() != 64
                    || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(bad("expected an instance and GitHub delivery fingerprint"));
                }
                let key = format!("{DELIVERY_PREFIX}{fingerprint}");
                self.db.exec(
                    PRUNE_DELIVERIES,
                    vec![DELIVERY_PREFIX.into(), DELIVERY_END.into(), t.into()],
                )?;
                let rows: Vec<Value> = self.db.rows(
                    RECORD_DELIVERY,
                    vec![
                        key.as_str().into(),
                        (t + DELIVERY_TTL_MS).into(),
                        (t + crate::github::PUSH_KEPT_MS).into(),
                        crate::github::push_key(instance).as_str().into(),
                        push.into(),
                        crate::github::deploy_key(instance).as_str().into(),
                        opt(a["pending"].as_str()),
                        key.as_str().into(),
                        t.into(),
                        DELIVERY_PREFIX.into(),
                        DELIVERY_END.into(),
                        t.into(),
                        DELIVERY_LIMIT.into(),
                    ],
                )?;
                json!(if !rows.is_empty() {
                    "recorded"
                } else if self.setting_value(&key, t)?.is_some() {
                    "duplicate"
                } else {
                    "full"
                })
            }
            "linked.account_usage" => {
                json!(self.linked_account_usage(s("instance"), s("account"), t)?)
            }
            "linked.save" => self.linked_save(a, t)?,
            "linked.forget" => self.linked_forget(s("instance"), s("previous"), t)?,
            "linked.revoke.claim" => {
                self.linked_revoke_claim(s("instance"), s("account"), s("lease"), t)?
            }
            "setting.get" => {
                #[derive(Deserialize)]
                struct Row {
                    value: String,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT value FROM settings WHERE key = ? AND expires_at > ?",
                    vec![s("key").into(), t.into()],
                )?;
                row.map_or(Value::Null, |r| json!(r.value))
            }
            "setting.put" => {
                self.db.exec(
                    "INSERT OR REPLACE INTO settings (key, value, expires_at) VALUES (?, ?, ?)",
                    vec![
                        s("key").into(),
                        s("value").into(),
                        (t + a["ttl_ms"].as_i64().unwrap_or(EXPECTED_TTL_MS)).into(),
                    ],
                )?;
                Value::Null
            }
            "scaleway.compute.activate" => {
                use crate::ingest::scaleway_compute as compute;
                let target = &a["target"];
                let instance = target["instance"].as_str().unwrap_or_default();
                let name = target["name"].as_str().unwrap_or_default();
                let registered: compute::Registered =
                    serde_json::from_value(a["registered"].clone())?;
                let pin = &registered.pin;
                let Some(record) = self
                    .setting_value(&crate::instances::key(instance), t)?
                    .and_then(|raw| {
                        serde_json::from_str::<crate::instances::record::Instance>(&raw).ok()
                    })
                    .filter(|record| target["version"].as_u64() == Some(record.version))
                else {
                    return Ok(json!(false));
                };
                if pin.binding(instance).is_none()
                    || compute::project_scope(&record, name)
                        .ok()
                        .map(|(project, _)| project)
                        != Some(pin.project.as_str())
                {
                    return Ok(json!(false));
                }
                let account = s("account");
                let store = s("store");
                if !matches!(&record.account, crate::instances::record::AccountRef::Linked { account_id: Some(id) } if id == account)
                    || store.len() != 32
                    || !store.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Ok(json!(false));
                }
                // In a shared account, only a slot of this instance's own namespace
                // (docs/plans/shared-tenant-scaleway.md).
                let group = self.linked_group(account, t)?;
                let slot = pin.binding(instance).unwrap_or_default();
                if (record.shared_sites || group.is_some())
                    && !group.is_some_and(|group| {
                        group.permits_secret(&record, &slot)
                            && group.store_id().is_none_or(|id| id == store)
                    })
                {
                    return Ok(json!(false));
                }
                let key = compute::registry_key(instance);
                let mut registry = self
                    .setting_value(&key, t)?
                    .map(|raw| serde_json::from_str::<compute::Registry>(&raw))
                    .transpose()?
                    .unwrap_or_else(|| compute::Registry {
                        account: account.into(),
                        store: store.into(),
                        pins: Vec::new(),
                    });
                if registry.account != account
                    || registry.store != store
                    || registry.pins.len() >= compute::MAX_GENERATIONS
                    || registry.pins.iter().any(|entry| &entry.pin == pin)
                    || *pin
                        != compute::next_pin(instance, &pin.project, target["generation"].as_str())
                    || target["fingerprint"].as_str() != Some(&registered.fingerprint)
                    || registry
                        .active(&pin.project)
                        .map(|pin| pin.generation.as_str())
                        != target["generation"].as_str()
                {
                    return Ok(json!(false));
                }
                registry.pins.push(registered);
                self.setting_keep(
                    &key,
                    &serde_json::to_string(&registry)?,
                    t + compute::ACTIVE_TTL_MS,
                )?;
                json!(true)
            }
            "digitalocean.compute.activate" => {
                use crate::ingest::digitalocean_compute as compute;
                let target = &a["target"];
                let instance = target["instance"].as_str().unwrap_or_default();
                let name = target["name"].as_str().unwrap_or_default();
                let registered: compute::Registered =
                    serde_json::from_value(a["registered"].clone())?;
                let pin = &registered.pin;
                let Some(record) = self
                    .setting_value(&crate::instances::key(instance), t)?
                    .and_then(|raw| {
                        serde_json::from_str::<crate::instances::record::Instance>(&raw).ok()
                    })
                    .filter(|record| target["version"].as_u64() == Some(record.version))
                else {
                    return Ok(json!(false));
                };
                if pin.binding(instance).is_none()
                    || compute::team_scope(&record, name)
                        .ok()
                        .map(|(team, _)| team)
                        != Some(pin.team.as_str())
                {
                    return Ok(json!(false));
                }
                let account = s("account");
                let store = s("store");
                if !matches!(&record.account, crate::instances::record::AccountRef::Linked { account_id: Some(id) } if id == account)
                    || store.len() != 32
                    || !store.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Ok(json!(false));
                }
                // In a shared account, only a slot of this instance's own namespace.
                let group = self.linked_group(account, t)?;
                let slot = pin.binding(instance).unwrap_or_default();
                if (record.shared_sites || group.is_some())
                    && !group.is_some_and(|group| {
                        group.permits_secret(&record, &slot)
                            && group.store_id().is_none_or(|id| id == store)
                    })
                {
                    return Ok(json!(false));
                }
                let key = compute::registry_key(instance);
                let mut registry = self
                    .setting_value(&key, t)?
                    .map(|raw| serde_json::from_str::<compute::Registry>(&raw))
                    .transpose()?
                    .unwrap_or_else(|| compute::Registry {
                        account: account.into(),
                        store: store.into(),
                        pins: Vec::new(),
                    });
                if registry.account != account
                    || registry.store != store
                    || registry.pins.len() >= compute::MAX_GENERATIONS
                    || registry.pins.iter().any(|entry| &entry.pin == pin)
                    || *pin != compute::next_pin(instance, &pin.team, target["generation"].as_str())
                    || target["fingerprint"].as_str() != Some(&registered.fingerprint)
                    || registry
                        .active(&pin.team)
                        .map(|pin| pin.generation.as_str())
                        != target["generation"].as_str()
                {
                    return Ok(json!(false));
                }
                registry.pins.push(registered);
                self.setting_keep(
                    &key,
                    &serde_json::to_string(&registry)?,
                    t + compute::ACTIVE_TTL_MS,
                )?;
                json!(true)
            }
            "scaleway.ingest.replace" => {
                let key = crate::ingest::run_key(s("run"));
                let previous = self.setting_value(&key, t)?;
                if previous.as_deref() != Some(s("previous")) {
                    return Ok(json!(false));
                }
                let next: crate::ingest::RunRecord = serde_json::from_str(s("value"))?;
                if next.run != s("run") || next.host != "scaleway" || next.scaleway.is_none() {
                    return Err(bad("the updated Scaleway ingest record does not match"));
                }
                self.db.exec(
                    "UPDATE settings SET value = ? WHERE key = ? AND expires_at > ?",
                    vec![s("value").into(), key.as_str().into(), t.into()],
                )?;
                json!(true)
            }
            "scaleway.ingest.pending" => {
                #[derive(Deserialize)]
                struct Row {
                    value: String,
                }
                let rows: Vec<Row> = self.db.rows(
                    "SELECT value FROM settings
                     WHERE key >= 'ingest:run:' AND key < 'ingest:run;'
                     AND expires_at > ? AND json_valid(value)
                     AND json_extract(value, '$.host') = 'scaleway'
                     AND json_extract(value, '$.scaleway.next_ms') BETWEEN 1 AND ?
                     AND json_extract(value, '$.scaleway.lease_until_ms') <= ?
                     ORDER BY json_extract(value, '$.scaleway.next_ms'), key LIMIT 2",
                    vec![t.into(), t.into(), t.into()],
                )?;
                json!(rows.into_iter().map(|row| row.value).collect::<Vec<_>>())
            }
            "cf.tenancy.convert" => self.convert_sites(a, t)?,
            "cf.tenancy.rereview" => self.rereview_sites(a, t)?,
            crate::instances::tenancy::zone::OP => self.own_tenant_zone(a, t)?,
            "cf.tenancy.dedicated.begin" | "cf.tenancy.dedicated.finish" => {
                self.dedicated_sites_write(op == "cf.tenancy.dedicated.begin", a, t)?
            }
            "cf.tenancy.admit" => {
                use crate::instances::{self, tenancy};
                let target = &a["target"];
                let Some(instance) = target["instance"].as_str() else {
                    return Ok(json!(false));
                };
                let Some(account) = target["account"].as_str() else {
                    return Ok(json!(false));
                };
                let Some(revision) = target["revision"].as_u64() else {
                    return Ok(json!(false));
                };
                if !self.admins()?.iter().any(|admin| admin == s("person")) {
                    return Ok(json!(false));
                }
                let Some(raw) = self.setting_value(&instances::key(instance), t)? else {
                    return Ok(json!(false));
                };
                let record: instances::record::Instance = serde_json::from_str(&raw)?;
                if !record.shared_sites
                    || tenancy::profile_problem(&record).is_some()
                    || tenancy::linked_id(&record) != Some(account)
                    || target["version"].as_u64() != Some(record.version)
                {
                    return Ok(json!(false));
                }
                let link: Option<crate::linked::Link> = self
                    .setting_value(&crate::linked::key(instance), t)?
                    .filter(|raw| !raw.is_empty())
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()?;
                if !link.is_some_and(|link| {
                    link.account_id == account
                        && link.owned_by(s("person"))
                        && target["linked_ms"].as_i64() == Some(link.linked_ms)
                }) {
                    return Ok(json!(false));
                }
                let existing = self.linked_group(account, t)?;
                #[derive(serde::Deserialize)]
                struct Kept {
                    key: String,
                    value: String,
                }
                let rows: Vec<Kept> = self.db.rows(
                    "SELECT key,value FROM settings WHERE expires_at > ? AND ((key >= 'instance:' AND key < 'instance;') OR (key >= 'link:' AND key < 'link;'))",
                    vec![t.into()],
                )?;
                for row in rows {
                    if let Some(id) = row.key.strip_prefix("instance:") {
                        if id != instance
                            && serde_json::from_str::<instances::record::Instance>(&row.value)
                                .is_ok_and(|candidate| {
                                    tenancy::linked_id(&candidate) == Some(account)
                                        && !candidate.shared_sites
                                        && !existing.as_ref().is_some_and(|group| {
                                            group.accepts_incumbent_sibling(&candidate)
                                        })
                                })
                        {
                            return Ok(json!("An existing dedicated instance uses this account."));
                        }
                    } else if let Some(id) = row.key.strip_prefix("link:")
                        && id != instance
                        && serde_json::from_str::<crate::linked::Link>(&row.value)
                            .is_ok_and(|link| link.account_id == account)
                    {
                        let opted_in = self
                            .setting_value(&instances::key(id), t)?
                            .and_then(|raw| {
                                serde_json::from_str::<instances::record::Instance>(&raw).ok()
                            })
                            .is_some_and(|candidate| {
                                tenancy::linked_id(&candidate) == Some(account)
                                    && (candidate.shared_sites
                                        || existing.as_ref().is_some_and(|group| {
                                            group.accepts_incumbent_sibling(&candidate)
                                        }))
                            });
                        if !opted_in {
                            return Ok(json!(
                                "An existing OAuth link uses this account without Shared Sites admission."
                            ));
                        }
                    }
                }
                if self
                    .setting_value(&crate::linked::revoke_key(account), t)?
                    .is_some_and(|lease| !lease.is_empty())
                {
                    return Ok(json!(
                        "An OAuth unlink is completing in this account. Review the admission again."
                    ));
                }
                let key = tenancy::key(account);
                let mut group = existing.unwrap_or_else(|| tenancy::Group::new(account.into()));
                if let Err(reason) = group.admit(instance, revision) {
                    return Ok(json!(reason));
                }
                self.setting_keep(
                    &key,
                    &tenancy::value(&group)?,
                    t.saturating_add(instances::KEPT_MS),
                )?;
                json!(true)
            }
            "cf.tenancy.reserve_stage" => self.reserve_sites_stage(a, t)?,
            crate::instances::account_move::OP => self.move_instance(a, t)?,
            "cf.tenancy.resident_write" => self.begin_resident_write(a, t)?,
            "ledger.zone_move_record" => self.zone_move_record(a, t)?,
            "cf.tenancy.secret.begin" => self.begin_tenancy_secret(a, t)?,
            "cf.tenancy.secret.record" => self.record_tenancy_secret(a, t)?,
            "cf.tenancy.jobs_audit" => {
                use crate::instances::{self, tenancy};
                let key = tenancy::key(s("account"));
                let Some(raw) = self.setting_value(&key, t)? else {
                    return Ok(json!(false));
                };
                let mut group: tenancy::Group = serde_json::from_str(&raw)?;
                let Some(raw) = self.setting_value(&instances::key(s("instance")), t)? else {
                    return Ok(json!(false));
                };
                let record: instances::record::Instance = serde_json::from_str(&raw)?;
                if a["version"].as_u64() != Some(record.version)
                    || tenancy::linked_id(&record) != Some(group.account_id.as_str())
                {
                    return Ok(json!(
                        "The approved instance changed. Review Jobs setup again."
                    ));
                }
                if let Err(reason) = group.claim_jobs_audit(&record, s("bucket")) {
                    return Ok(json!(reason));
                }
                self.setting_keep(
                    &key,
                    &tenancy::value(&group)?,
                    t.saturating_add(instances::KEPT_MS),
                )?;
                json!(true)
            }
            // A tenant retire's release (docs/plans/shared-sites-accounts.md, "Retiring a
            // tenant"): only its own entries, at the approved revision.
            crate::instances::tenancy::retiring::OP => {
                use crate::instances::tenancy;
                let key = tenancy::key(s("account"));
                let Some(raw) = self.setting_value(&key, t)? else {
                    return Ok(json!(true));
                };
                let mut group: tenancy::Group = serde_json::from_str(&raw)?;
                let Some(revision) = a["revision"].as_u64() else {
                    return Ok(json!(false));
                };
                match group.retire_tenant(s("instance"), revision) {
                    Ok(false) => {}
                    Ok(true) => self.setting_keep(
                        &key,
                        &tenancy::value(&group)?,
                        t.saturating_add(crate::instances::KEPT_MS),
                    )?,
                    Err(reason) => return Ok(json!(reason)),
                }
                json!(true)
            }
            "cf.tenancy.reserve" | "cf.tenancy.finish" | "cf.tenancy.domain"
            | "cf.tenancy.store" | "cf.tenancy.token" | "cf.tenancy.release" => {
                use crate::instances::{self, tenancy};
                let proof: Option<tenancy::Proof> = if op == "cf.tenancy.reserve" {
                    Some(serde_json::from_value(a["proof"].clone())?)
                } else {
                    None
                };
                let account = proof
                    .as_ref()
                    .map_or(s("account"), |proof| proof.account_id.as_str());
                let key = tenancy::key(account);
                let Some(raw) = self.setting_value(&key, t)? else {
                    return Ok(json!(false));
                };
                let mut group: tenancy::Group = serde_json::from_str(&raw)?;
                if let Some(proof) = proof {
                    let Some(raw) = self.setting_value(&instances::key(&proof.instance), t)? else {
                        return Ok(json!(false));
                    };
                    let record: instances::record::Instance = serde_json::from_str(&raw)?;
                    let link: Option<crate::linked::Link> = self
                        .setting_value(&crate::linked::key(&proof.instance), t)?
                        .filter(|raw| !raw.is_empty())
                        .map(|raw| serde_json::from_str(&raw))
                        .transpose()?;
                    if !link.is_some_and(|link| {
                        link.account_id == group.account_id
                            && a["linked_ms"].as_i64() == Some(link.linked_ms)
                    }) {
                        return Ok(json!("The instance's independent OAuth link changed."));
                    }
                    if let Err(reason) = group.reserve(&record, &proof, s("token")) {
                        return Ok(json!(reason));
                    }
                } else if op == "cf.tenancy.domain" {
                    if !group.record_domain(
                        s("instance"),
                        s("token"),
                        s("hostname"),
                        s("provider_id"),
                    ) {
                        return Ok(json!(false));
                    }
                } else if op == "cf.tenancy.release" {
                    let zone = a["zone"].as_str().zip(a["zone_id"].as_str());
                    if !group.release(s("instance"), s("token"), a["hostname"].as_str(), zone) {
                        return Ok(json!(false));
                    }
                } else if op == "cf.tenancy.store" {
                    if !group.record_store(s("instance"), s("token"), s("store")) {
                        return Ok(json!(false));
                    }
                } else if op == "cf.tenancy.token" {
                    if !group.record_token(s("instance"), s("token"), s("id")) {
                        return Ok(json!(false));
                    }
                } else if !group.finish(s("token")) {
                    return Ok(json!(false));
                }
                self.setting_keep(
                    &key,
                    &tenancy::value(&group)?,
                    t.saturating_add(instances::KEPT_MS),
                )?;
                json!(true)
            }
            "instance.record_save" => {
                use crate::instances::{self, rename::Stored};
                let key = instances::key(s("instance"));
                let prior = self.setting_value(&key, t)?;
                let current = match prior.as_deref().map(Stored::parse).transpose()? {
                    Some(Stored::Record(record)) => Some(record),
                    None => None,
                    Some(Stored::Tombstone(_)) => return Ok(json!(false)),
                };
                if serde_json::to_value(&current)? != a["base"] {
                    return Ok(json!(false));
                }
                let next: instances::record::Instance = serde_json::from_str(s("record"))?;
                use instances::tenancy;
                let incumbent = if let Some(existing) = current.as_deref()
                    && let Some(account) = tenancy::linked_id(existing)
                    && let Some(group) = self.linked_group(account, t)?
                    && group.is_incumbent(&existing.id)
                {
                    let person = s("person");
                    if !self.admins()?.iter().any(|admin| admin == person)
                        && !self
                            .owners(crate::membership::key(&existing.id))?
                            .iter()
                            .any(|owner| owner == person)
                    {
                        return Err(bad(
                            "An instance owner must approve incumbent record edits.",
                        ));
                    }
                    group
                        .incumbent_edit(existing, &next)
                        .map_err(|reason| bad(&reason))?;
                    true
                } else {
                    false
                };
                if let Some(previous) = current.as_deref().filter(|record| record.shared_sites) {
                    if !next.shared_sites || previous.account != next.account {
                        return Err(bad(
                            "A Shared Sites record cannot change tenancy or account.",
                        ));
                    }
                } else if current.is_some() && next.shared_sites {
                    return Err(bad(
                        "Shared Sites admission is available for new instance records only.",
                    ));
                }
                if let Some(account) = tenancy::linked_id(&next) {
                    let stored = self.setting_value(&tenancy::key(account), t)?;
                    let group: Option<tenancy::Group> =
                        stored.map(|raw| serde_json::from_str(&raw)).transpose()?;
                    if let Some(reason) = tenancy::profile_problem_in(&next, group.as_ref()) {
                        return Err(bad(reason));
                    }
                    if let Some(group) = group {
                        if (!next.shared_sites && !incumbent) || group.active.is_some() {
                            return Err(bad(
                                "The shared Sites account is in use or requires explicit tenancy.",
                            ));
                        }
                        if tenancy::resources(&next)
                            .iter()
                            .any(|resource| group.conflict(&next.id, resource).is_some())
                        {
                            return Err(bad(
                                "A shared Sites resource belongs to a sibling instance.",
                            ));
                        }
                    }
                }

                if crate::federation::changed(current.as_deref(), &next)
                    && !self.admins()?.iter().any(|id| id == s("person"))
                    && !self
                        .owners(crate::membership::key(&next.id))?
                        .iter()
                        .any(|id| id == s("person"))
                {
                    return Err(bad(
                        "only an instance owner can set or remove MCP Federation trust",
                    ));
                }
                self.setting_keep(&key, s("record"), t.saturating_add(instances::KEPT_MS))?;
                json!(true)
            }
            // The platform's own write of `data.dehydrate` (docs/plans/data-dehydrate.md): a
            // verify run's `verified`, a stale report's `frozen`, the deletion's `dehydrated`.
            // Nothing else of the record changes, and only against the record as stored.
            "instance.dehydrate_save" => {
                use crate::instances::{self, rename::Stored};
                let key = instances::key(s("instance"));
                let prior = self.setting_value(&key, t)?;
                let current = match prior.as_deref().map(Stored::parse).transpose()? {
                    Some(Stored::Record(record)) => record,
                    _ => return Ok(json!(false)),
                };
                if serde_json::to_value(&current)? != a["base"] {
                    return Ok(json!(false));
                }
                let next: instances::record::Instance = serde_json::from_str(s("record"))?;
                if let Some(why) = crate::data_store::dehydrate_system_problem(&current, &next) {
                    return Err(bad(&why));
                }
                self.setting_keep(&key, s("record"), t.saturating_add(instances::KEPT_MS))?;
                json!(true)
            }
            "instance.jobs_audit_save" => {
                use crate::instances::{self, rename::Stored};
                let key = instances::key(s("instance"));
                let prior = self.setting_value(&key, t)?;
                let current = prior.as_deref().map(Stored::parse).transpose()?;
                if let Some(Stored::Record(record)) = &current {
                    let incumbent = if let Some(account) = instances::tenancy::linked_id(record) {
                        self.linked_group(account, t)?
                            .is_some_and(|group| group.is_incumbent(&record.id))
                    } else {
                        false
                    };
                    // A tenant saves Jobs only once its own audit bucket is reserved to it
                    // (`cf.tenancy.jobs_audit`); the incumbent's footprint stays as approved.
                    let next: instances::record::Instance = serde_json::from_str(s("record"))?;
                    let reserved = record.shared_sites
                        && next.shared_sites
                        && next.account == record.account
                        && match (
                            instances::tenancy::linked_id(record),
                            crate::jobs_audit::configured_bucket(&next),
                        ) {
                            (Some(account), Some(bucket)) => {
                                self.linked_group(account, t)?.is_some_and(|group| {
                                    instances::tenancy::profile_problem_in(&next, Some(&group))
                                        .is_none()
                                        && group.jobs_audit_claim(record, bucket) == Ok(true)
                                })
                            }
                            _ => false,
                        };
                    if incumbent || (record.shared_sites && !reserved) {
                        return Err(bad(
                            "New Jobs configuration is outside the approved shared account footprint.",
                        ));
                    }
                }
                let link: Option<crate::linked::Link> = self
                    .setting_value(&crate::linked::key(s("instance")), t)?
                    .filter(|text| !text.is_empty())
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?;
                if let (Some(Stored::Record(current)), Some(link)) = (current, link)
                    && Some(link.account_id.as_str()) == a["base"]["account"]["account_id"].as_str()
                    && serde_json::to_value(current)? == a["base"]
                {
                    self.setting_keep(&key, s("record"), t.saturating_add(instances::KEPT_MS))?;
                    json!(true)
                } else {
                    json!(false)
                }
            }
            "digitalocean.health.history" => {
                let instance = s("instance");
                let mut history = self.droplet_history(instance, t)?;
                for job in &mut history {
                    if let Some(fields) = job.as_object_mut() {
                        fields.remove("audit_retry_at");
                    }
                }
                if let Some(id) = a["id"].as_str() {
                    let job = history
                        .into_iter()
                        .find(|job| job["id"].as_str() == Some(id));
                    json!({"instance":instance,"job":job})
                } else {
                    for job in &mut history {
                        if let Some(fields) = job.as_object_mut() {
                            fields.remove("events");
                        }
                    }
                    json!({"instance":instance,"jobs":history})
                }
            }
            "digitalocean.health.audit_due" => {
                #[derive(Deserialize)]
                struct Row {
                    instance: String,
                    job: String,
                }
                let rows: Vec<Row> = self.db.rows(
                    "SELECT substr(settings.key, length('digitalocean-droplet-history:') + 1) AS instance,
                            jobs.value AS job
                       FROM settings, json_each(CASE WHEN json_valid(settings.value)
                                                     THEN settings.value ELSE '[]' END) AS jobs
                      WHERE settings.key >= 'digitalocean-droplet-history:'
                        AND settings.key < 'digitalocean-droplet-history;'
                        AND settings.expires_at > ?
                        AND json_extract(jobs.value, '$.audit_status') IN ('pending', 'retrying')
                        AND coalesce(json_extract(jobs.value, '$.audit_retry_at'), 0) <= ?
                     ORDER BY coalesce(json_extract(jobs.value, '$.audit_retry_at'), 0), settings.key, jobs.key
                     LIMIT 2",
                    vec![t.into(), t.into()],
                )?;
                let output = rows
                    .into_iter()
                    .map(|row| -> Result<Value> {
                        let mut job: Value = serde_json::from_str(&row.job)?;
                        if let Some(fields) = job.as_object_mut() {
                            fields.remove("audit_retry_at");
                        }
                        Ok(json!({"instance":row.instance,"job":job}))
                    })
                    .collect::<Result<Vec<_>>>()?;
                json!(output)
            }
            "digitalocean.health.audit_claim" | "digitalocean.health.audit_finish" => {
                use crate::digitalocean::health;
                use crate::jobs_audit::ExportStatus;

                let instance = s("instance");
                let id = s("id");
                let mut history = self.droplet_history(instance, t)?;
                let Some(job) = history.iter_mut().find(|row| {
                    row["id"].as_str() == Some(id)
                        && matches!(row["audit_status"].as_str(), Some("pending" | "retrying"))
                }) else {
                    return Ok(json!(false));
                };
                if op == "digitalocean.health.audit_claim" {
                    if job["audit_retry_at"].as_i64().unwrap_or(0) > t {
                        return Ok(json!(false));
                    }
                    job["audit_retry_at"] = json!(t + 5 * 60 * 1000);
                } else {
                    let status: ExportStatus = serde_json::from_value(a["status"].clone())?;
                    if status == ExportStatus::Pending {
                        return Err(bad("invalid finished audit export status"));
                    }
                    job["audit_status"] = json!(status);
                    if status != ExportStatus::Retrying
                        && let Some(fields) = job.as_object_mut()
                    {
                        fields.remove("audit_retry_at");
                    }
                }
                self.db.exec(
                    "UPDATE settings SET value = ? WHERE key = ? AND expires_at > ?",
                    vec![
                        serde_json::to_string(&history)?.as_str().into(),
                        health::history_key(instance).as_str().into(),
                        t.into(),
                    ],
                )?;
                json!(true)
            }
            "digitalocean.health.replace" => {
                use crate::digitalocean::health;
                let instance = s("instance");
                let previous = a["previous"]
                    .as_str()
                    .ok_or_else(|| bad("expected previous Droplet job"))?;
                let value = a["value"]
                    .as_str()
                    .ok_or_else(|| bad("expected new Droplet job"))?;
                let matches = self
                    .setting_value(&health::job_key(instance), t)?
                    .as_deref()
                    == Some(previous);
                if matches {
                    self.keep_droplet_job(instance, value, t)?;
                }
                json!(matches)
            }
            "data-ingest.bucket.put" | crate::ingest::connections::RESEAL => {
                use crate::ingest::connections as buckets;
                let target = &a["target"];
                let instance = target["instance"].as_str().unwrap_or_default();
                let name = target["name"].as_str().unwrap_or_default();
                let Some(record) = self
                    .setting_value(&crate::instances::key(instance), t)?
                    .and_then(|raw| {
                        serde_json::from_str::<crate::instances::record::Instance>(&raw).ok()
                    })
                    .filter(|record| target["version"].as_u64() == Some(record.version))
                else {
                    return Ok(json!(false));
                };
                let value = s("value");
                let next: buckets::Saved = serde_json::from_str(value)?;
                if buckets::scope(&record, name).ok().as_deref() != Some(&next.scope) {
                    return Ok(json!(false));
                }
                let key = buckets::key(instance, name);
                let previous = self
                    .setting_value(&key, t)?
                    .map(|raw| serde_json::from_str::<buckets::Saved>(&raw))
                    .transpose()?;
                if previous.as_ref().map(buckets::generation).as_deref()
                    != target["generation"].as_str()
                {
                    return Ok(json!(false));
                }
                // A re-seal only moves a v1 key of this same access scope to its v2 scope.
                if op == buckets::RESEAL
                    && !previous.is_some_and(|saved| {
                        buckets::sealed(&record, name, &saved.scope).ok()
                            == Some(buckets::Sealed::Legacy)
                    })
                {
                    return Ok(json!(false));
                }
                self.setting_keep(&key, value, t + crate::digitalocean::TOKEN_KEPT_MS)?;
                json!(true)
            }
            "data-ingest.droplet.pending" | "data-ingest.droplet.list" => {
                #[derive(Deserialize)]
                struct Row {
                    value: String,
                }
                const PREFIX: &str = "key >= 'do-ingest-run:' AND key < 'do-ingest-run;'
                    AND expires_at > ? AND json_valid(value)";
                let rows: Vec<Row> = if op == "data-ingest.droplet.pending" {
                    self.db.rows(
                        &format!(
                            "SELECT value FROM settings WHERE {PREFIX}
                            AND json_extract(value, '$.next_ms') BETWEEN 1 AND ?
                            AND json_extract(value, '$.lease_until_ms') <= ?
                            ORDER BY json_extract(value, '$.next_ms') LIMIT 4"
                        ),
                        vec![t.into(), t.into(), t.into()],
                    )?
                } else {
                    self.db.rows(
                        &format!(
                            "SELECT value FROM settings WHERE {PREFIX}
                            AND json_extract(value, '$.plan.job.instance') = ?
                            ORDER BY json_extract(value, '$.started_ms') DESC LIMIT 100"
                        ),
                        vec![t.into(), s("instance").into()],
                    )?
                };
                json!(rows.into_iter().map(|row| row.value).collect::<Vec<_>>())
            }
            "digitalocean.health.pending" => {
                #[derive(Deserialize)]
                struct Row {
                    value: String,
                }
                let rows: Vec<Row> = self.db.rows(
                    "SELECT value FROM settings
                     WHERE key >= 'digitalocean-droplet-job:' AND key < 'digitalocean-droplet-job;'
                     AND expires_at > ? AND json_valid(value) AND json_extract(value, '$.next_ms') BETWEEN 1 AND ?
                     AND json_extract(value, '$.lease_until_ms') <= ?
                     ORDER BY json_extract(value, '$.next_ms') LIMIT 4",
                    vec![t.into(), t.into(), t.into()],
                )?;
                json!(rows.into_iter().map(|row| row.value).collect::<Vec<_>>())
            }
            "digitalocean.token.put"
            | "digitalocean.spaces.put"
            | "digitalocean.health.token"
            | "digitalocean.health.start" => {
                use crate::digitalocean::{self, health, spaces};
                let scoped_spaces = op == "digitalocean.spaces.put";
                let scoped_health = matches!(
                    op,
                    "digitalocean.health.token" | "digitalocean.health.start"
                );
                let target = &a["target"];
                let id = target["instance"]
                    .as_str()
                    .ok_or_else(|| bad("expected an instance ID"))?;
                let record = self
                    .setting_value(&crate::instances::key(id), t)?
                    .and_then(|text| {
                        serde_json::from_str::<crate::instances::record::Instance>(&text).ok()
                    })
                    .filter(|record| crate::digitalocean::matches_target(record, target))
                    .filter(|record| !scoped_spaces || spaces::binding(record).is_some())
                    .filter(|record| !scoped_health || health::enabled(record));
                if record.is_none() {
                    return Err(bad(
                        "the approved DigitalOcean configuration changed; review it again",
                    ));
                }
                let value = a["value"]
                    .as_str()
                    .ok_or_else(|| bad("expected a sealed token"))?;
                let key = match op {
                    "digitalocean.spaces.put" => spaces::key(id),
                    "digitalocean.health.token" => health::token_key(id),
                    "digitalocean.health.start" => {
                        let key = health::job_key(id);
                        if let Some(prior) = self.setting_value(&key, t)? {
                            let job: health::Job = serde_json::from_str(&prior)?;
                            if !job.terminal() {
                                return Err(bad("a previous Droplet job is still outstanding"));
                            }
                        }
                        let configured = self.setting_value(&health::token_key(id), t)?;
                        if configured.as_deref() != a["credential_before"].as_str()
                            || configured.is_none()
                        {
                            return Err(bad(
                                "the provisioning credential changed; review the plan again",
                            ));
                        }
                        self.keep_droplet_job(id, value, t)?;
                        return Ok(Value::Null);
                    }
                    _ => digitalocean::token_key(id),
                };
                self.setting_keep(&key, value, t + crate::digitalocean::TOKEN_KEPT_MS)?;
                Value::Null
            }
            "setting.replace" => {
                let key = s("key");
                let previous = a["previous"]
                    .as_str()
                    .ok_or_else(|| bad("expected previous setting"))?;
                let value = a["value"]
                    .as_str()
                    .ok_or_else(|| bad("expected new setting"))?;
                let matches = self.setting_value(key, t)?.as_deref() == Some(previous);
                if matches {
                    self.setting_keep(
                        key,
                        value,
                        t + a["ttl_ms"].as_i64().unwrap_or(EXPECTED_TTL_MS),
                    )?;
                }
                json!(matches)
            }
            "link.set" => {
                self.db.exec(
                    "INSERT OR REPLACE INTO links (service_user_id, standard_user_id, approved_at, approved_with) VALUES (?, ?, ?, ?)",
                    vec![
                        s("service_user_id").into(),
                        s("standard_user_id").into(),
                        t.into(),
                        s("passkey_id").into(),
                    ],
                )?;
                Value::Null
            }
            "caller.of" => match self.user(s("user_id"))? {
                Some(user) => to_value(Caller {
                    acting_for: self.acting_for(&user.id)?,
                    run: None,
                    user,
                }),
                None => Value::Null,
            },
            "oauth.client_add" => {
                let user = self.create("service", s("name"), None)?;
                let id = random()?[..22].to_string();
                self.db.exec(
                    "INSERT INTO oauth_clients (id, name, redirect_uris, service_user_id, created_at) VALUES (?, ?, ?, ?, ?)",
                    vec![
                        id.as_str().into(),
                        s("name").into(),
                        a["redirect_uris"].to_string().into(),
                        user.id.as_str().into(),
                        t.into(),
                    ],
                )?;
                json!({ "id": id, "service_user_id": user.id })
            }
            "oauth.client_get" => {
                let row: Option<Value> = self.db.row(
                    "SELECT * FROM oauth_clients WHERE id = ?",
                    vec![s("id").into()],
                )?;
                row.unwrap_or(Value::Null)
            }
            "oauth.service_registered" => {
                let row: Option<Value> = self.db.row(
                    "SELECT 1 AS registered FROM oauth_clients WHERE service_user_id = ? LIMIT 1",
                    vec![s("service_user_id").into()],
                )?;
                json!(row.is_some())
            }
            "oauth.clients" => {
                let rows: Vec<Value> = self.db.rows(
                    "SELECT c.id, c.name, c.redirect_uris, c.service_user_id, c.created_at, l.standard_user_id FROM oauth_clients c LEFT JOIN links l ON l.service_user_id = c.service_user_id ORDER BY c.created_at",
                    vec![],
                )?;
                to_value(rows)
            }
            "oauth.client_remove" => {
                #[derive(Deserialize)]
                struct Row {
                    service_user_id: String,
                }
                let row: Option<Row> = self.db.row(
                    "SELECT service_user_id FROM oauth_clients WHERE id = ?",
                    vec![s("id").into()],
                )?;
                let row = row.ok_or_else(|| bad("no such OAuth client"))?;
                for q in [
                    "DELETE FROM oauth_tokens WHERE service_user_id = ?",
                    "DELETE FROM links WHERE service_user_id = ?",
                ] {
                    self.db.exec(q, vec![row.service_user_id.as_str().into()])?;
                }
                self.db.exec(
                    "DELETE FROM oauth_clients WHERE id = ?",
                    vec![s("id").into()],
                )?;
                json!({ "removed": s("id"), "service_user_id": row.service_user_id })
            }
            "oauth.request_add" => {
                let id = random()?;
                self.db.exec(
                    "INSERT INTO oauth_requests (id, client_id, redirect_uri, challenge, state, expires_at) VALUES (?, ?, ?, ?, ?, ?)",
                    vec![
                        id.as_str().into(),
                        s("client_id").into(),
                        s("redirect_uri").into(),
                        s("challenge").into(),
                        opt(a["state"].as_str()),
                        (t + REQUEST_TTL_MS).into(),
                    ],
                )?;
                json!(id)
            }
            "oauth.request_get" => {
                let row: Option<Value> = self.db.row(
                    "SELECT * FROM oauth_requests WHERE id = ? AND expires_at > ?",
                    vec![s("id").into(), t.into()],
                )?;
                row.ok_or_else(|| bad("this sign-in request is used or has expired"))?
            }
            "oauth.request_remove" => {
                self.db.exec(
                    "DELETE FROM oauth_requests WHERE id = ?",
                    vec![s("id").into()],
                )?;
                Value::Null
            }
            "oauth.code_add" => {
                self.db.exec(
                    "INSERT INTO oauth_codes (hash, client_id, redirect_uri, challenge, expires_at) VALUES (?, ?, ?, ?, ?)",
                    vec![
                        s("hash").into(),
                        s("client_id").into(),
                        s("redirect_uri").into(),
                        s("challenge").into(),
                        (t + a["ttl_ms"].as_i64().unwrap_or(120_000)).into(),
                    ],
                )?;
                Value::Null
            }
            "oauth.code_take" => {
                let row: Option<Value> = self.db.row(
                    "SELECT * FROM oauth_codes WHERE hash = ? AND expires_at > ?",
                    vec![s("hash").into(), t.into()],
                )?;
                self.db.exec(
                    "DELETE FROM oauth_codes WHERE hash = ? OR expires_at <= ?",
                    vec![s("hash").into(), t.into()],
                )?;
                row.ok_or_else(|| bad("invalid_grant: the code is used or has expired"))?
            }
            "oauth.token_add" => {
                self.db.exec(
                    "INSERT INTO oauth_tokens (hash, kind, client_id, service_user_id, expires_at, created_at) VALUES (?, ?, ?, ?, ?, ?)",
                    vec![
                        s("hash").into(),
                        s("kind").into(),
                        opt(a["client_id"].as_str()),
                        s("service_user_id").into(),
                        (t + a["ttl_ms"].as_i64().unwrap_or(3_600_000)).into(),
                        t.into(),
                    ],
                )?;
                Value::Null
            }
            "oauth.token_get" => {
                let row: Option<Value> = self.db.row(
                    "SELECT * FROM oauth_tokens WHERE hash = ? AND kind = ? AND expires_at > ?",
                    vec![s("hash").into(), s("kind").into(), t.into()],
                )?;
                row.unwrap_or(Value::Null)
            }
            "oauth.token_remove" => {
                self.db.exec(
                    "DELETE FROM oauth_tokens WHERE hash = ?",
                    vec![s("hash").into()],
                )?;
                Value::Null
            }
            "oauth.tokens" => {
                let rows: Vec<Value> = self.db.rows(
                    "SELECT kind, client_id, service_user_id, expires_at, created_at FROM oauth_tokens WHERE expires_at > ? ORDER BY created_at",
                    vec![t.into()],
                )?;
                to_value(rows)
            }
            // Proxy credentials: kind 'proxy', held by the person who issued them, known
            // outside the Directory only by the first 12 characters of their hash.
            "proxy.token_add" => {
                let ttl_ms = a["ttl_ms"]
                    .as_i64()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| bad("ttl_ms must be a positive whole number"))?;
                self.db.exec(
                    "INSERT INTO oauth_tokens (hash, kind, client_id, service_user_id, label, expires_at, created_at) VALUES (?, 'proxy', NULL, ?, ?, ?, ?)",
                    vec![
                        s("hash").into(),
                        s("user_id").into(),
                        s("label").into(),
                        t.saturating_add(ttl_ms).into(),
                        t.into(),
                    ],
                )?;
                Value::Null
            }
            "proxy.token_get" => {
                let row: Option<Value> = self.db.row(
                    crate::proxy::TOKEN_GET_SQL,
                    vec![s("hash").into(), t.into()],
                )?;
                row.unwrap_or(Value::Null)
            }
            // An app's session credential (`session_credential`, docs/plans/agent-git.md): kind
            // 'app_git', held by the app's grant (its service user) while it is linked to a
            // person, pushing only under `scope`, the app's branch namespace. Counted, and
            // revoked, with the grant's other tokens: per-app Disconnect and removing the person.
            "app_git.add" => {
                let ttl_ms = a["ttl_ms"]
                    .as_i64()
                    .filter(|v| *v > 0 && *v <= crate::proxy::APP_GIT_MAX_MS)
                    .ok_or_else(|| bad("ttl_ms must be positive and at most 4 hours"))?;
                let scope = s("scope");
                if !crate::source::push::is_namespace(scope) {
                    return Err(bad(
                        "an app git credential's scope is an app's branch namespace",
                    ));
                }
                let linked = self.count(
                    crate::proxy::APP_GIT_LINKED_SQL,
                    vec![s("grant").into(), s("person").into()],
                )?;
                if linked != 1 {
                    return Err(bad("the app is not linked to this person"));
                }
                self.db.exec(
                    crate::proxy::APP_GIT_ADD_SQL,
                    vec![
                        s("hash").into(),
                        s("grant").into(),
                        s("label").into(),
                        t.saturating_add(ttl_ms).into(),
                        t.into(),
                        scope.into(),
                    ],
                )?;
                self.db
                    .exec(crate::proxy::APP_GIT_SWEEP_SQL, vec![t.into()])?;
                Value::Null
            }
            // An AI agent run's git grant (`docs/plans/ai-agents.md`): kind 'run_grant', held by
            // the person the run acts for, pushing only the branches under `scope`.
            "run_grant.add" => {
                let ttl_ms = a["ttl_ms"]
                    .as_i64()
                    .filter(|v| *v > 0 && *v <= 24 * 3_600_000)
                    .ok_or_else(|| bad("ttl_ms must be positive and at most a day"))?;
                let scope = s("scope");
                if !scope.starts_with("claude/ai-agent-") {
                    return Err(bad(
                        "a run grant's scope is an AI agent run's branch prefix",
                    ));
                }
                self.db.exec(
                    "INSERT INTO oauth_tokens (hash, kind, client_id, service_user_id, label, expires_at, created_at, scope) VALUES (?, 'run_grant', NULL, ?, ?, ?, ?, ?)",
                    vec![
                        s("hash").into(),
                        s("user_id").into(),
                        s("label").into(),
                        t.saturating_add(ttl_ms).into(),
                        t.into(),
                        scope.into(),
                    ],
                )?;
                // Expired grants go as new ones come.
                self.db.exec(
                    "DELETE FROM oauth_tokens WHERE kind = 'run_grant' AND expires_at <= ?",
                    vec![t.into()],
                )?;
                Value::Null
            }
            // Revokes a run's git grants for a person: scope equality, never a prefix match.
            // Answers how many went.
            "run_grant.revoke" => {
                #[derive(Deserialize)]
                struct Count {
                    n: i64,
                }
                let found: Option<Count> = self.db.row(
                    "SELECT COUNT(*) AS n FROM oauth_tokens WHERE kind = 'run_grant' AND scope = ? AND service_user_id = ?",
                    vec![s("scope").into(), s("user_id").into()],
                )?;
                self.db.exec(
                    "DELETE FROM oauth_tokens WHERE kind = 'run_grant' AND scope = ? AND service_user_id = ?",
                    vec![s("scope").into(), s("user_id").into()],
                )?;
                json!(found.map_or(0, |c| c.n))
            }
            // The live ones, and with `expired_within_ms` also those expired that recently.
            "proxy.tokens" => {
                let since = t - a["expired_within_ms"].as_i64().unwrap_or(0).max(0);
                let rows: Vec<Value> = self.db.rows(
                    "SELECT substr(o.hash, 1, 12) AS id, o.label AS label, u.name AS person, o.created_at AS created_at, o.expires_at AS expires_at FROM oauth_tokens o LEFT JOIN users u ON u.id = o.service_user_id WHERE o.kind = 'proxy' AND o.expires_at > ? ORDER BY o.created_at DESC",
                    vec![since.into()],
                )?;
                to_value(rows)
            }
            "proxy.token_remove" => {
                #[derive(Deserialize)]
                struct Count {
                    n: i64,
                }
                let id = crate::proxy::id(s("id")).map_err(|e| bad(&e))?;
                let count: Option<Count> = self.db.row(
                    "SELECT COUNT(*) AS n FROM oauth_tokens WHERE substr(hash, 1, 12) = ? AND kind = 'proxy'",
                    vec![id.into()],
                )?;
                match count.map_or(0, |c| c.n) {
                    0 => return Err(bad("no such proxy credential")),
                    1 => {}
                    _ => return Err(bad("this id names more than one credential")),
                }
                self.db.exec(
                    "DELETE FROM oauth_tokens WHERE substr(hash, 1, 12) = ? AND kind = 'proxy'",
                    vec![id.into()],
                )?;
                Value::Null
            }
            "approval.create" => {
                let expired = self.approvals_sweep(t)?;
                let digest = s("digest");
                let caller = s("caller_id");
                // An approval card (docs/plans/console-approvals-home.md) already open for the
                // same request, whoever asked, is answered instead; cards count against their
                // own, larger limit, so a person proposing several is not stopped.
                let card = s("kind") == crate::cards::KIND;
                if card {
                    let cards: Vec<approval::Record> =
                        self.approvals_where(crate::cards::OPEN_CARDS_SQL, vec![])?;
                    let key = a["summary"][crate::cards::REQUEST].as_str();
                    match crate::cards::open_for(&cards, key, caller) {
                        Ok(Some(r)) => {
                            return Ok(
                                json!({ "record": r, "existing": true, "expired": expired }),
                            );
                        }
                        Ok(None) => {}
                        Err(why) => return Err(bad(&why)),
                    }
                }
                let pending: Vec<approval::Record> = self.approvals_where(
                    "SELECT record FROM approvals WHERE caller_id = ? AND state = 'pending'",
                    vec![caller.into()],
                )?;
                if let Some(r) = pending.iter().find(|r| r.digest == digest) {
                    return Ok(json!({ "record": r, "existing": true, "expired": expired }));
                }
                let counted = pending
                    .iter()
                    .filter(|r| r.kind.name() != crate::cards::KIND)
                    .count();
                if !card && counted >= approval::MAX_PENDING_PER_CALLER {
                    return Err(bad(&format!(
                        "{counted} approvals already wait for this caller; ask again once one is decided or expired"
                    )));
                }
                let mut r = approval::new(
                    random()?[..22].to_string(),
                    approval::Kind::named(s("kind")),
                    s("subject").into(),
                    digest.into(),
                    a["summary"].clone(),
                    a["payload"].clone(),
                    caller.into(),
                    a["approver_id"].as_str().map(str::to_string),
                    t,
                );
                // A plan the person reads before deciding may ask to wait longer than its kind's
                // lifetime, up to a linked plan's 30 minutes, never more.
                if let Some(ms) = a["pending_ms"].as_i64() {
                    let ms = ms.clamp(60_000, approval::LINKED_PLAN_TTL_MS);
                    r.expires_ms = t.saturating_add(ms);
                }
                self.approval_put(&r)?;
                json!({ "record": r, "existing": false, "expired": expired })
            }
            // An approval card's new payload and digest (its writes replaced, or checked), only
            // while it is pending and still has the digest `was` it was read with.
            "approval.card_update" => {
                let id = s("id");
                let mut r = self
                    .approval_get(id)?
                    .ok_or_else(|| bad(&approval::Refusal::NotFound(id.into()).to_string()))?;
                approval::expire(&mut r, t);
                if let Some(why) = crate::cards::update_refusal(&r, s("was")) {
                    self.approval_put(&r)?;
                    return Ok(json!({ "record": r, "refused": why }));
                }
                r.payload = a["payload"].clone();
                r.digest = s("digest").to_string();
                if let Some(o) = r.summary.as_object_mut() {
                    o.insert("title".into(), r.payload["title"].clone());
                }
                self.approval_put(&r)?;
                json!({ "record": r })
            }
            // An approval card ended before approval by who proposed it or an owner: denied,
            // with `note`. Nothing changes, so no passkey.
            "approval.card_discard" => {
                let id = s("id");
                let mut r = self
                    .approval_get(id)?
                    .ok_or_else(|| bad(&approval::Refusal::NotFound(id.into()).to_string()))?;
                approval::expire(&mut r, t);
                if r.kind.name() != crate::cards::KIND || r.state != approval::State::Pending {
                    self.approval_put(&r)?;
                    return Ok(json!({ "record": r, "refused": format!("card {id} is not open") }));
                }
                r.state = approval::State::Denied;
                r.decided_ms = Some(t);
                r.note = Some(s("note").to_string());
                self.approval_put(&r)?;
                json!({ "record": r })
            }
            // The approval cards open, or that could have ended at or after `since_ms`.
            "approval.cards" => {
                let expired = self.approvals_sweep(t)?;
                let since = a["since_ms"].as_i64().unwrap_or(t);
                let cards: Vec<approval::Record> = self
                    .approvals_where(crate::cards::CARDS_SQL, vec![since.into(), since.into()])?;
                json!({ "cards": cards, "expired": expired })
            }
            "approval.list" => {
                let expired = self.approvals_sweep(t)?;
                let open: Vec<approval::Record> = self.approvals_where(
                    "SELECT record FROM approvals WHERE state IN ('pending', 'approved') ORDER BY expires_ms",
                    vec![],
                )?;
                json!({ "open": open, "expired": expired })
            }
            "approval.get" => to_value(self.approval_get(s("id"))?),
            // Expires those of approvals `ids` still open, with `note`: R1's rename, whose old
            // id their digests name. Answers the ids it expired.
            "approval.expire" => {
                let mut expired = Vec::new();
                for id in a["ids"].as_array().into_iter().flatten() {
                    let Some(mut r) = self.approval_get(id.as_str().unwrap_or_default())? else {
                        continue;
                    };
                    if matches!(
                        r.state,
                        approval::State::Pending | approval::State::Approved
                    ) {
                        r.state = approval::State::Expired;
                        r.note = Some(s("note").to_string());
                        self.approval_put(&r)?;
                        expired.push(r.id);
                    }
                }
                json!({ "expired": expired })
            }
            // A runner claims an approved record to run `tool` on it, once
            // (docs/plans/approvals-auto-run.md); a refusal answers why, with the record.
            "approval.claim" => {
                let id = s("id");
                let mut r = self
                    .approval_get(id)?
                    .ok_or_else(|| bad(&approval::Refusal::NotFound(id.into()).to_string()))?;
                let done = approval::claim(&mut r, s("tool"), t);
                self.approval_put(&r)?;
                match done {
                    Ok(()) => json!({ "record": r }),
                    Err(why) => json!({ "record": r, "refused": why.to_string() }),
                }
            }
            // How a claimed run ended: `answer`, or `error`; `next` is the approval it asked
            // for, marked as following this one when it is the same caller's and pending.
            "approval.outcome" => {
                let id = s("id");
                let mut r = self
                    .approval_get(id)?
                    .ok_or_else(|| bad(&approval::Refusal::NotFound(id.into()).to_string()))?;
                let next = match a["next"].as_str() {
                    Some(n) => match self.approval_get(n)? {
                        Some(mut child)
                            if child.caller_id == r.caller_id
                                && child.state == approval::State::Pending
                                && child.id != r.id =>
                        {
                            child.after = Some(r.id.clone());
                            self.approval_put(&child)?;
                            Some(child.id)
                        }
                        _ => None,
                    },
                    None => None,
                };
                let ended = match a["error"].as_str() {
                    Some(why) => Err(why),
                    None => Ok(&a["answer"]),
                };
                let summary = a["summary"].as_str().map(str::to_string);
                let changed = approval::finish(&mut r, ended, summary, next, t);
                if changed {
                    self.approval_put(&r)?;
                }
                json!({ "record": r, "changed": changed })
            }
            // The decided records (approved, used, denied, expired) that could have been decided
            // at or after `since_ms`: a decision is never after its expiry, so those expiring
            // since. `approvals::decided` narrows them by their decision time. Newest first.
            "approval.decided" => {
                let since = a["since_ms"].as_i64().unwrap_or(0);
                let decided: Vec<approval::Record> = self.approvals_where(
                    "SELECT record FROM approvals WHERE state IN ('approved', 'used', 'denied', 'expired') AND expires_ms >= ? ORDER BY expires_ms DESC LIMIT 1000",
                    vec![since.into()],
                )?;
                json!({ "decided": decided })
            }
            // The records the platform ran in the last day, newest first.
            "approval.recent" => {
                let ran: Vec<approval::Record> = self.approvals_where(
                    "SELECT record FROM approvals WHERE state IN ('approved', 'used', 'expired') ORDER BY expires_ms DESC",
                    vec![],
                )?;
                let mut ran: Vec<approval::Record> = ran
                    .into_iter()
                    .filter(|r| {
                        r.outcome.as_ref().is_some_and(|o| {
                            t.saturating_sub(o.finished_ms.unwrap_or(o.started_ms)) < DAY_MS
                        })
                    })
                    .collect();
                ran.sort_by_key(|r| {
                    std::cmp::Reverse(r.outcome.as_ref().map_or(0, |o| o.started_ms))
                });
                ran.truncate(50);
                json!({ "ran": ran })
            }
            // Delegation grants (docs/plans/approval-delegation.md): a person's or an agent's.
            "grant.list" => {
                let grants = match a["grantee_id"].as_str() {
                    Some(grantee) => self.approval_grants_where(
                        "SELECT record, uses_left, revoked_ms FROM approval_grants WHERE grantee_id = ? ORDER BY expires_ms DESC LIMIT 100",
                        vec![grantee.into()],
                    )?,
                    None => self.approval_grants_where(
                        "SELECT record, uses_left, revoked_ms FROM approval_grants WHERE person_id = ? ORDER BY expires_ms DESC LIMIT 100",
                        vec![s("person_id").into()],
                    )?,
                };
                json!({ "grants": grants })
            }
            "grant.get" => to_value(self.approval_grant_get(s("id"))?),
            // The person who granted it, an owner of its instance or an admin revokes a grant;
            // revoking again changes nothing.
            "grant.revoke" => {
                let id = s("id");
                let Some(mut g) = self.approval_grant_get(id)? else {
                    return Ok(json!({ "refused": format!("no grant {id}") }));
                };
                let who = s("person_id");
                let may = g.person_id == who
                    || self.admins()?.iter().any(|a| a == who)
                    || self
                        .owners(crate::membership::key(&g.spec.instance))?
                        .iter()
                        .any(|o| o == who);
                if !may {
                    return Ok(json!({ "refused": format!("grant {id} is not yours to revoke") }));
                }
                if g.revoked_ms.is_none() {
                    g.revoked_ms = Some(t);
                    g.revoked_by = Some(s("person_id").to_string());
                    self.approval_grant_put(&g)?;
                }
                json!({ "grant": g })
            }
            "approval.delegate" => {
                self.approval_delegate(s("id"), s("grant"), s("caller_id"), t)?
            }
            "approval.decide" | "approval.take" => {
                let id = s("id");
                let mut r = self
                    .approval_get(id)?
                    .ok_or_else(|| bad(&approval::Refusal::NotFound(id.into()).to_string()))?;
                let done = if op == "approval.decide" {
                    approval::decide(
                        &mut r,
                        a["approve"].as_bool().unwrap_or(false),
                        s("digest"),
                        s("person_id"),
                        t,
                    )
                } else {
                    approval::take(&mut r, s("digest"), s("caller_id"), t)
                };
                // An approved instance draft is applied here, in the same call, so nothing can
                // change the record between the check and the write.
                if op == "approval.decide"
                    && done.is_ok()
                    && r.state == approval::State::Approved
                    && r.kind.applies_on_approve()
                {
                    if r.kind.name() == pigeon_core::approval_grant::KIND {
                        self.apply_grant(&mut r, t, s("person_id"))?;
                    } else {
                        self.apply_draft(&mut r, t, s("person_id"))?;
                    }
                }
                // A refusal may still have changed the record, such as expiring it.
                self.approval_put(&r)?;
                match done {
                    Ok(()) => json!({ "record": r }),
                    Err(why) => json!({ "record": r, "refused": why.to_string() }),
                }
            }
            other => return Err(bad(&format!("the Directory has no operation `{other}`"))),
        })
    }
}

/// Calls the Directory.
pub async fn directory(env: &Env, op: &str, args: Value) -> Result<Value> {
    durable::call(env, BINDING, OBJECT, op, &args).await
}

fn parse<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T> {
    Ok(serde_json::from_value(v)?)
}

// ---- who is calling ----

/// The caller of `req`, from the Access token Access signed it with: a service token is a
/// service user, made one the first time it calls. An error says why there is none.
pub async fn caller(env: &Env, account: &Account, host: &str, req: &Request) -> Result<Caller> {
    if req.headers().get(identity::HEADER)?.is_none() {
        return Err(bad("the request carries no Access token"));
    }
    let expected = expected(env, account, host).await?;
    let claims = identity::caller(req, &expected)
        .await?
        .ok_or_else(|| bad("the request carries no Access token"))?;
    let client_id = claims
        .common_name
        .ok_or_else(|| bad("the Access token names no service token"))?;
    let found = directory(
        env,
        "service.find",
        json!({ "access_client_id": client_id }),
    )
    .await?;
    if !found.is_null() {
        return parse(found);
    }
    let session = Session::open(account).await?;
    let name = session.service_token_name(&client_id).await;
    let name = session
        .finish(name)
        .await?
        .unwrap_or_else(|| client_id.clone());
    let added = directory(
        env,
        "service.add",
        json!({ "access_client_id": client_id, "name": name }),
    )
    .await?;
    parse(added)
}

/// The issuer and audience the host's Access tokens carry, kept in the Directory for a day.
async fn expected(env: &Env, account: &Account, host: &str) -> Result<Expected> {
    let key = format!("access.expected.{host}");
    let kept = directory(env, "setting.get", json!({ "key": key })).await?;
    if let Some(kept) = kept.as_str() {
        let v: Value = serde_json::from_str(kept)?;
        return Ok(Expected {
            team_domain: v["team_domain"].as_str().unwrap_or_default().into(),
            aud: v["aud"].as_str().unwrap_or_default().into(),
        });
    }
    let session = Session::open(account).await?;
    let found = async {
        let team_domain = session.team_domain().await?;
        let aud = session
            .app_aud(host)
            .await?
            .ok_or_else(|| bad(&format!("no Access application on {host}")))?;
        Ok((team_domain, aud))
    }
    .await;
    let (team_domain, aud) = session.finish(found).await?;
    let value = json!({ "team_domain": team_domain, "aud": aud }).to_string();
    directory(env, "setting.put", json!({ "key": key, "value": value })).await?;
    Ok(Expected { team_domain, aud })
}

// ---- the capability ----

/// The normalized display name accepted by the console invitation forms.
pub(crate) fn invite_name(name: &str) -> std::result::Result<String, String> {
    let name = name.trim();
    let len = name.chars().count();
    if len == 0 || len > 64 || name.chars().any(char::is_control) {
        Err("a name is 1 to 64 characters, none of them control characters".into())
    } else {
        Ok(name.to_string())
    }
}

// ---- platform roles ----
//
// A person is the platform's `admin` or a member (docs/plans/capability-scoping.md, "Platform
// admin"). The role is platform-level, like identity: it lives here in `users`, which only home
// serves. Only an admin invites, removes or disconnects for others, removes another person's
// passkey, or makes someone an admin; the last admin stays one. The rules are the pure
// functions below, asked by the MCP tools and the console's writes alike (at `begin` and again
// at `finish`), with the role read from the Directory each time, never from a carried caller.

/// The admin role, as the Directory keeps it.
pub const ADMIN: &str = "admin";

/// Why the last admin cannot go or be made a member.
pub const LAST_ADMIN: &str =
    "this is the platform's last admin; make another person an admin first";

/// Why a person's last passkey cannot be removed.
pub const LAST_PASSKEY: &str = "this is the user's last passkey; add another first";

/// The person `caller` acts as: themselves when a person, else the person a service user acts
/// for. A service user acting for no one is no person.
pub fn person_of(caller: &Caller) -> Option<&User> {
    if caller.user.kind == "standard" {
        Some(&caller.user)
    } else {
        caller.acting_for.as_ref().filter(|u| u.kind == "standard")
    }
}

/// Whether a person who is an admin (`admin`) may do `what`, which only an admin does.
pub fn admin_only(admin: bool, what: &str) -> std::result::Result<(), String> {
    if admin {
        Ok(())
    } else {
        Err(format!("only an admin can {what}"))
    }
}

/// Whether `person` (an admin or not) may remove a passkey of `owner`, who has `owner_keys`
/// passkeys: their own, or anyone's as an admin; never anyone's last.
pub fn passkey_removal(
    person: &str,
    admin: bool,
    owner: &str,
    owner_keys: usize,
) -> std::result::Result<(), String> {
    if person != owner {
        admin_only(admin, "remove another person's passkey")?;
    }
    if owner_keys <= 1 {
        return Err(LAST_PASSKEY.into());
    }
    Ok(())
}

/// Whether `target` may be made an admin (`make`) or a member, given today's `admins`: the last
/// admin stays one. Who asks is checked by [`admin_only`].
pub fn role_change(admins: &[String], target: &str, make: bool) -> std::result::Result<(), String> {
    if !make && admins.len() <= 1 && admins.iter().any(|a| a == target) {
        return Err(LAST_ADMIN.into());
    }
    Ok(())
}

/// Why a person cannot remove themselves.
pub const SELF_REMOVAL: &str = "you cannot remove yourself; another admin can";

/// Whether `remover` (an admin or not) may remove the user `target`, given today's `admins`:
/// only an admin may, never themselves, and the last admin stays.
pub fn person_removal(
    remover: &str,
    admin: bool,
    admins: &[String],
    target: &str,
) -> std::result::Result<(), String> {
    admin_only(admin, "remove a user")?;
    if remover == target {
        return Err(SELF_REMOVAL.into());
    }
    if admins.len() <= 1 && admins.iter().any(|a| a == target) {
        return Err(LAST_ADMIN.into());
    }
    Ok(())
}

/// What removing a user deletes, in the Directory, each statement bound to the user's id in
/// every `?`, in order. The apps acting for them are disconnected first, as `app.disconnect`
/// does (their own tokens and push registrations go; the apps and their OAuth clients stay,
/// acting for no one, until an admin allows them again): left with live tokens and no person,
/// they would act as the platform's own automation, which membership does not limit. Then
/// everything that is the user's own: service ids, passkeys, links, link requests, the tokens
/// they hold (proxy tokens and run grants they issued included), their OAuth client (a service
/// user's), console sessions, enrolment links, push registrations, instance roles, an app
/// override (a service user's), and the user.
#[doc(hidden)]
pub const REMOVE_USER: [&str; 13] = [
    "DELETE FROM oauth_tokens WHERE kind != 'proxy' AND service_user_id IN (SELECT service_user_id FROM links WHERE standard_user_id = ?)",
    "DELETE FROM apns_devices WHERE person_id = ? OR service_user_id = ? OR service_user_id IN (SELECT service_user_id FROM links WHERE standard_user_id = ?)",
    "DELETE FROM service_ids WHERE user_id = ?",
    "DELETE FROM passkeys WHERE user_id = ?",
    "DELETE FROM links WHERE service_user_id = ? OR standard_user_id = ?",
    "DELETE FROM link_requests WHERE service_user_id = ? OR standard_user_id = ?",
    "DELETE FROM oauth_tokens WHERE service_user_id = ?",
    "DELETE FROM oauth_clients WHERE service_user_id = ?",
    "DELETE FROM sessions WHERE user_id = ?",
    "DELETE FROM enrolments WHERE user_id = ?",
    "DELETE FROM members WHERE person_id = ?",
    "DELETE FROM app_assignments WHERE service_user_id = ?",
    "DELETE FROM users WHERE id = ?",
];

/// `n` and `noun`, plural when `n` is not 1.
fn counted(n: i64, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// The lines the console's `user-remove` dialog shows of a `users.removal` answer: what goes,
/// in plain words, and that it cannot be undone.
pub fn removal_lines(r: &Value) -> Vec<String> {
    let n = |k: &str| r[k].as_f64().unwrap_or(0.0) as i64;
    let name = r["user"]["name"].as_str().unwrap_or("This person");
    let mut lines = vec![format!(
        "{name} is removed and can no longer sign in or approve."
    )];
    lines.push(format!("Deletes {}.", counted(n("passkeys"), "passkey")));
    lines.push(format!(
        "Ends {}.",
        counted(n("sessions"), "console session")
    ));
    let roles: Vec<String> = r["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| {
            format!(
                "{} ({})",
                x["instance"].as_str().unwrap_or_default(),
                x["role"].as_str().unwrap_or_default()
            )
        })
        .collect();
    if r["admin"] == true {
        lines.push("Ends their admin role.".into());
    }
    if roles.is_empty() {
        lines.push("Removes no instance roles.".into());
    } else {
        lines.push(format!("Removes their roles: {}.", roles.join(", ")));
    }
    let last: Vec<&str> = r["last_owner_of"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !last.is_empty() {
        lines.push(format!(
            "They are the last owner of {}; admins stay owners there.",
            last.join(", ")
        ));
    }
    // Rolled up into apps when the answer has them (`crate::delegates`), each with how many
    // clients or roles it has; else one per service user, as before.
    let apps: Vec<String> = match r["app_groups"].as_array() {
        Some(groups) => groups
            .iter()
            .map(|a| {
                let label = a["label"].as_str().unwrap_or("an app");
                let roles = a["roles"].as_f64().unwrap_or(0.0) as i64;
                let clients = a["clients"].as_f64().unwrap_or(1.0) as i64;
                if roles > 1 {
                    format!("{label} ({roles} roles)")
                } else if clients > 1 {
                    format!("{label} ({clients} clients)")
                } else {
                    label.to_string()
                }
            })
            .collect(),
        None => r["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| a["name"].as_str().unwrap_or("an app").to_string())
            .collect(),
    };
    if apps.is_empty() {
        lines.push("No apps act for them.".into());
    } else {
        lines.push(format!(
            "Disconnects {} acting for them, revoking their tokens: {}.",
            counted(apps.len() as i64, "app"),
            apps.join(", ")
        ));
    }
    if n("tokens") > 0 {
        lines.push(format!(
            "Revokes {} they hold.",
            counted(n("tokens"), "token")
        ));
    }
    lines.push("This cannot be undone.".into());
    lines
}

/// The lines the console's app disconnect dialog shows: each of `asked` still in `app`
/// ([`crate::delegates::still_members`]), with its live tokens, and what stays.
pub fn disconnect_lines(app: &Value, asked: &[String]) -> Vec<String> {
    let label = app["label"].as_str().unwrap_or("The app");
    let going = crate::delegates::still_members(app, asked);
    let mut lines = vec![format!(
        "Disconnects {label}: {} of {}.",
        counted(going.len() as i64, "client"),
        counted(app["clients"].as_i64().unwrap_or(0), "client")
    )];
    for m in app["members"].as_array().into_iter().flatten() {
        let id = m["id"].as_str().unwrap_or_default();
        if !going.iter().any(|g| g == id) {
            continue;
        }
        lines.push(format!(
            "{} ({id}): revokes {}.",
            m["name"].as_str().unwrap_or("A client"),
            counted(m["tokens"].as_i64().unwrap_or(0), "live token")
        ));
    }
    lines.push("Each acts for no one after; signing in again with a passkey reconnects it.".into());
    lines
}

/// Refuses removing the user `target` unless `person` may now ([`person_removal`]).
pub async fn check_person_removal(env: &Env, person: &User, target: &str) -> Result<()> {
    let admins: Vec<String> = parse(directory(env, "users.admins", json!({})).await?)?;
    let admin = admins.iter().any(|a| a == &person.id);
    person_removal(&person.id, admin, &admins, target).map_err(|e| bad(&e))
}

/// Whether the person `id` is an admin, read from the Directory now.
pub async fn is_admin(env: &Env, id: &str) -> Result<bool> {
    let admins: Vec<String> = parse(directory(env, "users.admins", json!({})).await?)?;
    Ok(admins.iter().any(|a| a == id))
}

/// The person `cx`'s caller acts as, or why there is none.
pub fn acting_person<'a>(cx: &'a Context<'a>) -> Result<&'a User> {
    cx.caller
        .and_then(person_of)
        .ok_or_else(|| bad("this needs a person: a person, or an app or agent acting for one"))
}

/// Refuses `what` unless `person` is an admin now.
pub async fn require_admin(env: &Env, person: &User, what: &str) -> Result<()> {
    admin_only(is_admin(env, &person.id).await?, what).map_err(|e| bad(&e))
}

/// Refuses removing the passkey `key` unless `person` may ([`passkey_removal`]).
pub async fn check_passkey_removal(env: &Env, person: &User, key: &str) -> Result<()> {
    let k = directory(env, "passkey.owner", json!({ "id": key })).await?;
    let owner = k["user_id"].as_str().unwrap_or_default();
    let keys = k["keys"].as_u64().unwrap_or(0) as usize;
    let admin = person.id != owner && is_admin(env, &person.id).await?;
    passkey_removal(&person.id, admin, owner, keys).map_err(|e| bad(&e))
}

/// Refuses making `target` an admin (`make`) or a member unless `person` is an admin and the
/// change keeps one ([`role_change`]).
pub async fn check_role_change(env: &Env, person: &User, target: &str, make: bool) -> Result<()> {
    let admins: Vec<String> = parse(directory(env, "users.admins", json!({})).await?)?;
    admin_only(
        admins.iter().any(|a| a == &person.id),
        "make a person an admin or a member",
    )
    .and_then(|()| role_change(&admins, target, make))
    .map_err(|e| bad(&e))
}

/// Refuses changing who belongs to `instance` unless `person` is its owner or a platform admin
/// now ([`crate::membership::Access::may_manage`]).
pub async fn check_member_set(env: &Env, person: &User, instance: &str) -> Result<()> {
    crate::membership::access(env, &person.id)
        .await?
        .may_manage(instance)
        .map_err(|e| bad(&e))
}

/// Sets `person`'s role on `instance` (`none` removes them); the Directory keeps the last owner.
async fn set_member(env: &Env, instance: &str, person: &str, role: &str) -> Result<Value> {
    let role = crate::membership::parse_setting(role).map_err(|e| bad(&e))?;
    directory(
        env,
        "members.set",
        json!({ "instance": instance, "person_id": person, "role": role.map(|r| r.name()) }),
    )
    .await
}

/// Users, on the hostname whose Access tokens say who calls and whose `/auth` pages take
/// passkeys.
pub struct Users {
    pub host: String,
}

/// Who a site enrolment is for, which decides the allowlist check it needs.
enum Visitor<'a> {
    /// A standard user: the site's allowlist is not asked.
    Standard,
    /// A site user about to be created.
    New,
    /// An existing site user, admitted as sign-in would admit them.
    Existing(&'a User),
}

impl Users {
    /// The enrolment link: on `site` when given (so the passkey is made for that host), else
    /// on the platform's own host.
    fn enrol_url(&self, code: &str, site: Option<&str>) -> String {
        match site {
            Some(site) => format!("https://{site}/_pigeon/enrol?code={code}"),
            None => format!("https://{}/auth/enrol?code={code}", self.host),
        }
    }

    /// The approved binding of `host`, when given, checked against the site's allowlist for
    /// the visitor about to be enrolled: a new site user needs the allowlist to admit new site
    /// visitors (the rule the console enforces); an existing user needs what sign-in needs.
    async fn site_scope(
        &self,
        env: &Env,
        host: Option<&str>,
        visitor: Visitor<'_>,
    ) -> Result<Option<String>> {
        let Some(host) = host else {
            return Ok(None);
        };
        let (_, zone) = self
            .host
            .split_once('.')
            .ok_or_else(|| bad("platform host has no zone"))?;
        let (scope, config) = crate::site_passkeys::approved(env, zone, host).await?;
        match visitor {
            Visitor::Standard => {}
            Visitor::New => crate::site_passkeys::admit_new_visitors(&config)?,
            Visitor::Existing(user) => {
                if !pigeon_core::site_auth::allowed(&config, host, &user.id, &user.kind) {
                    return Err(bad("the site's allowlist does not admit this user"));
                }
            }
        }
        Ok(Some(scope))
    }

    /// Creates a user, a standard one or a site user when `site` is given, and answers them
    /// with a single-use enrolment link.
    async fn standard_with_link(&self, env: &Env, name: &str, site: Option<&str>) -> Result<Value> {
        let scope = self.site_scope(env, site, Visitor::New).await?;
        self.enrol_new_user(env, name, site, scope.as_deref()).await
    }

    /// Issues an enrollment for a caller-validated site binding, or a platform enrollment.
    pub(crate) async fn enrol_new_user(
        &self,
        env: &Env,
        name: &str,
        site: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Value> {
        self.new_user(env, name, site, scope, false).await
    }

    /// As [`Users::enrol_new_user`]; `admin` only for the platform's first person.
    async fn new_user(
        &self,
        env: &Env,
        name: &str,
        site: Option<&str>,
        scope: Option<&str>,
        admin: bool,
    ) -> Result<Value> {
        let kind = match site {
            Some(host) => format!("site:{host}"),
            None => "standard".to_string(),
        };
        let user = directory(
            env,
            "users.create",
            json!({ "kind": kind, "name": name, "site_scope": scope, "admin": admin }),
        )
        .await?;
        let id = user["id"].as_str().unwrap_or_default();
        // A new person sees the home instance until an owner or admin gives them more
        // (docs/plans/membership.md); the first person is an admin, owner everywhere.
        if site.is_none() && !admin {
            crate::membership::grant(env, id, None, crate::membership::Role::Viewer).await?;
        }
        let code = directory(
            env,
            "enrol.create",
            json!({ "user_id": id, "site_scope": scope }),
        )
        .await?;
        Ok(json!({
            "user": user,
            "enrol": self.enrol_url(code.as_str().unwrap_or_default(), site),
            "expires_in_minutes": ENROL_TTL_MS / 60_000,
        }))
    }

    /// Refuses a console write of `users` that its person may not make, asked at `begin` and
    /// again at `finish`, with the role read now: the same rules as the MCP tools.
    async fn write_rule(&self, env: &Env, w: &Write<'_>) -> Result<()> {
        let person = w.person;
        match w.action.id {
            "passkey-remove" => check_passkey_removal(env, person, w.text()).await,
            "app-disconnect" | "app-group-disconnect" => {
                require_admin(env, person, "disconnect an app").await
            }
            "invite" => require_admin(env, person, "invite a person").await,
            "person-admin" => {
                let make = w.change["admin"].as_bool().unwrap_or(false);
                check_role_change(env, person, w.text(), make).await
            }
            "member-set" => check_member_set(env, person, w.text()).await,
            "user-remove" => check_person_removal(env, person, w.text()).await,
            other => Err(bad(&format!("users makes no write `{other}`"))),
        }
    }

    /// Makes a console write of `users`, approved by its person's passkey.
    async fn write(&self, env: &Env, w: &Write<'_>) -> Result<Value> {
        self.write_rule(env, w).await?;
        let target = w.text();
        Ok(match w.action.id {
            "passkey-remove" => {
                directory(env, "passkey.remove", json!({ "id": target })).await?;
                json!({ "message": "The passkey is removed." })
            }
            "app-disconnect" => {
                let gone = directory(env, "app.disconnect", json!({ "id": target })).await?;
                json!({ "message": format!(
                    "{} is disconnected: its tokens are revoked and it acts for no one.",
                    gone["name"].as_str().unwrap_or("The app")
                ) })
            }
            "app-group-disconnect" => {
                let gone = directory(
                    env,
                    "app.disconnect_app",
                    json!({ "id": target, "members": w.change["members"] }),
                )
                .await?;
                let n = gone["disconnected"].as_array().map_or(0, Vec::len);
                let label = gone["label"].as_str().unwrap_or("The app");
                json!({ "message": if n == 1 {
                    format!("{label} is disconnected: its tokens are revoked and it acts for no one.")
                } else {
                    format!("{label} is disconnected: {n} clients' tokens are revoked and they act for no one.")
                } })
            }
            "invite" => {
                let made = self.enrol_new_user(env, target, None, None).await?;
                let link = made["enrol"].as_str().unwrap_or_default().to_string();
                json!({
                    "message": format!("{target} is added. Send them this link to register a passkey: it works once, within 15 minutes."),
                    "link": link,
                    // The new console's ShowOnce (P3).
                    "reveal": {
                        "value": link,
                        "note": format!("Send this link to {target}. They register their own passkey from it, within 15 minutes."),
                        "kind": "invite",
                    },
                })
            }
            "person-admin" => {
                let make = w.change["admin"].as_bool().unwrap_or(false);
                let done = directory(
                    env,
                    "users.set_admin",
                    json!({ "id": target, "admin": make }),
                )
                .await?;
                let name = done["name"].as_str().unwrap_or("The person");
                json!({ "message": if make {
                    format!("{name} is now an admin.")
                } else {
                    format!("{name} is now a member.")
                } })
            }
            "member-set" => {
                let role = w.change["role"].as_str().unwrap_or_default();
                let person = w.change["person"].as_str().unwrap_or_default();
                let done = set_member(env, target, person, role).await?;
                let name = done["name"].as_str().unwrap_or("The person");
                json!({ "message": match done["role"].as_str() {
                    Some(r) => format!("{name} is now {r} on {target}."),
                    None => format!("{name} no longer belongs to {target}."),
                } })
            }
            "user-remove" => {
                let done =
                    directory(env, "users.remove", json!({ "id": target, "person": true })).await?;
                let name = done["removed"]["name"].as_str().unwrap_or("The person");
                json!({ "message": format!("{name} is removed.") })
            }
            other => return Err(bad(&format!("users makes no write `{other}`"))),
        })
    }

    async fn run(&self, cx: &Context<'_>, tool: &str, args: &Value) -> Result<Value> {
        let env = cx.env;
        let service = || {
            cx.caller
                .filter(|c| c.user.kind == "service")
                .ok_or_else(|| bad("only a service user can do this"))
        };
        Ok(match tool {
            "users_whoami" => match cx.caller {
                Some(c) => {
                    let mut out = to_value(c);
                    let person = if c.user.kind == "standard" {
                        Some(&c.user)
                    } else {
                        c.acting_for.as_ref().filter(|u| u.kind == "standard")
                    };
                    out["initials"] = person.map_or(Value::Null, |u| json!(initials(&u.name)));
                    out["picture"] = Value::Null;
                    out
                }
                None => json!({ "caller": null, "why": cx.caller_note }),
            },
            "users_list" => directory(env, "users.list", json!({})).await?,
            "users_people" => {
                let raw = directory(env, "users.people", json!({})).await?;
                let users: Vec<User> = serde_json::from_value(raw["users"].clone())?;
                let rows = |k: &str| raw[k].as_array().cloned().unwrap_or_default();
                let clients: Vec<String> = rows("clients")
                    .iter()
                    .filter_map(|c| c["service_user_id"].as_str().map(str::to_string))
                    .collect();
                let admins: Vec<String> = parse(raw["admins"].clone())?;
                let grants: Vec<crate::delegates::Grant> = rows("grants")
                    .iter()
                    .map(crate::delegates::Grant::from_row)
                    .collect();
                people(
                    &users,
                    &rows("links"),
                    &rows("passkeys"),
                    &clients,
                    &admins,
                    &grants,
                )
            }
            // The platform's first person is its first admin.
            "users_bootstrap" => {
                let n = directory(env, "users.standard_count", json!({})).await?;
                if n.as_i64().unwrap_or(0) > 0 {
                    return Err(bad("a standard user exists; invite with users_invite"));
                }
                self.new_user(env, arg(args, "name")?, None, None, true)
                    .await?
            }
            "users_invite" => {
                require_admin(env, acting_person(cx)?, "invite a person").await?;
                let site = args["site"].as_str();
                self.standard_with_link(env, arg(args, "name")?, site)
                    .await?
            }
            "users_enrol" => {
                let site = args["site"].as_str();
                let user: Option<User> = parse(
                    directory(env, "users.get", json!({ "id": arg(args, "user_id")? })).await?,
                )?;
                let user = user
                    .filter(|u| {
                        u.kind == "standard"
                            || site.is_some_and(|host| u.kind == format!("site:{host}"))
                    })
                    .ok_or_else(|| bad("no such standard user, or user of that site"))?;
                // A link to register a passkey is a way in: for anyone but oneself, an admin's.
                let me = acting_person(cx)?;
                if user.id != me.id {
                    require_admin(env, me, "add a passkey for another person").await?;
                }
                let visitor = if user.kind == "standard" {
                    Visitor::Standard
                } else {
                    Visitor::Existing(&user)
                };
                let scope = self.site_scope(env, site, visitor).await?;
                if user.kind != "standard"
                    && directory(env, "users.site_scope", json!({ "id": user.id })).await?
                        != to_value(&scope)
                {
                    return Err(bad(
                        "user belongs to a previous site binding; invite them again",
                    ));
                }
                let code = directory(
                    env,
                    "enrol.create",
                    json!({ "user_id": user.id, "site_scope": scope }),
                )
                .await?;
                json!({ "user": user, "enrol": self.enrol_url(code.as_str().unwrap_or_default(), site) })
            }
            "users_link" => {
                let me = service()?;
                let standard = match args["standard_user_id"].as_str() {
                    Some(id) => {
                        let person: Option<User> =
                            parse(directory(env, "users.get", json!({ "id": id })).await?)?;
                        person
                            .filter(|u| u.kind == "standard")
                            .ok_or_else(|| bad("no such standard user"))?
                            .id
                    }
                    None => {
                        let all: Vec<User> =
                            parse(directory(env, "users.list", json!({})).await?["users"].clone())?;
                        let people: Vec<User> =
                            all.into_iter().filter(|u| u.kind == "standard").collect();
                        match people.as_slice() {
                            [one] => one.id.clone(),
                            _ => return Err(bad("name the standard user: standard_user_id")),
                        }
                    }
                };
                let id = directory(
                    env,
                    "link.request",
                    json!({ "service_user_id": me.user.id, "standard_user_id": standard }),
                )
                .await?;
                json!({
                    "approve": format!("https://{}/auth/link?request={}", self.host, id.as_str().unwrap_or_default()),
                    "expires_in_minutes": REQUEST_TTL_MS / 60_000,
                })
            }
            "users_unlink" => {
                let id = match args["service_user_id"].as_str() {
                    Some(id) => id.to_string(),
                    None => service()?.user.id.clone(),
                };
                directory(env, "link.remove", json!({ "service_user_id": id })).await?;
                json!({ "unlinked": id })
            }
            "users_remove" => {
                let id = arg(args, "id")?;
                if cx.caller.is_some_and(|c| c.user.id == id) {
                    return Err(bad(SELF_REMOVAL));
                }
                check_person_removal(env, acting_person(cx)?, id).await?;
                directory(env, "users.remove", json!({ "id": id })).await?
            }
            "users_remove_preview" => {
                let id = arg(args, "id")?;
                require_admin(env, acting_person(cx)?, "remove a user").await?;
                let r = directory(env, "users.removal", json!({ "id": id })).await?;
                json!({ "removal": r, "plain": removal_lines(&r) })
            }
            "users_admin" => {
                let id = arg(args, "id")?;
                let make = args["admin"]
                    .as_bool()
                    .ok_or_else(|| bad("admin is true or false"))?;
                check_role_change(env, acting_person(cx)?, id, make).await?;
                directory(env, "users.set_admin", json!({ "id": id, "admin": make })).await?
            }
            "instance_members" => {
                let instance = arg(args, "instance")?;
                let access = crate::membership::access(env, &acting_person(cx)?.id).await?;
                if !access
                    .instances
                    .iter()
                    .any(|i| i == crate::membership::key(instance))
                {
                    return Err(bad(&format!("no instance `{instance}`")));
                }
                access
                    .check(Some(instance), crate::membership::Role::Viewer)
                    .map_err(|e| bad(&e))?;
                directory(env, "members.list", json!({ "instance": instance })).await?
            }
            "instance_member_set" => {
                let instance = arg(args, "instance")?;
                check_member_set(env, acting_person(cx)?, instance).await?;
                set_member(env, instance, arg(args, "person")?, arg(args, "role")?).await?
            }
            "apps_cleanup" => {
                require_admin(env, acting_person(cx)?, "clean up apps").await?;
                crate::delegates::cleanup_plan(cx, args).await?
            }
            "apps_cleanup_apply" => {
                require_admin(env, acting_person(cx)?, "clean up apps").await?;
                crate::delegates::cleanup_apply(cx, args).await?
            }
            "users_rename" => {
                directory(
                    env,
                    "users.rename",
                    json!({ "id": arg(args, "id")?, "name": arg(args, "name")? }),
                )
                .await?
            }
            other => return Err(unknown(other)),
        })
    }
}

impl Capability for Users {
    fn name(&self) -> &'static str {
        "users"
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        vec![pigeon_core::versions::Component::began(
            "users",
            pigeon_core::versions::Kind::Capability,
        )]
    }

    fn sections(&self) -> Vec<Section> {
        vec![Section {
            area: "access",
            id: "people",
            title: "People",
            description: "Who can sign in, with their passkeys and the apps acting for them. An invite is a one-time link to register a passkey.",
            order: 30,
        }]
    }

    fn tools(&self) -> Vec<Tool> {
        let one =
            |name: &'static str, description: &'static str, field: &str, required: bool| Tool {
                name,
                description,
                input_schema: json!({
                    "type": "object",
                    "properties": { field: { "type": "string" } },
                    "required": if required { vec![field] } else { vec![] },
                }),
            };
        vec![
            Tool::bare(
                "users_whoami",
                "Who is calling: the user, and the standard user they act for when linked.",
            ),
            Tool::bare(
                "users_list",
                "Every user, standard and service, with links and passkey counts.",
            ),
            Tool::bare(
                "users_people",
                "The people who can sign in, with their passkeys and the apps and services acting for them.",
            ),
            one(
                "users_bootstrap",
                "Create the first standard user, only while there is none, and answer a \
                 single-use link where they register a passkey.",
                "name",
                true,
            ),
            Tool {
                name: "users_invite",
                description: "Create a standard user (an admin only) and answer a single-use \
                 link where they register a passkey. With `site` (a host such as notes.pigeon.dev), create a \
                 site user for that host instead, with a link on that host.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "name": { "type": "string" }, "site": { "type": "string" } },
                    "required": ["name"]
                }),
            },
            Tool {
                name: "users_enrol",
                description: "Answer a single-use link where a standard user registers another \
                 passkey. With `site`, the link is on that host, for a site user of it.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "user_id": { "type": "string" }, "site": { "type": "string" } },
                    "required": ["user_id"]
                }),
            },
            one(
                "users_link",
                "Ask for the calling service user to act for a standard user (the only one, \
                 when there is one). Answers a link the person opens to approve with a passkey.",
                "standard_user_id",
                false,
            ),
            one(
                "users_unlink",
                "End a service user's link (the caller's, by default).",
                "service_user_id",
                false,
            ),
            one(
                "users_remove",
                "Remove a user (`id`) and everything that is theirs: passkeys, console sessions, \
                 instance roles, links, enrolment links, push registrations, the tokens they \
                 hold and their OAuth client. Apps acting for a removed person are disconnected: \
                 their tokens are revoked and they act for no one. Only an admin can; nobody \
                 removes themselves, and the last admin stays. Cannot be undone; \
                 users_remove_preview shows what it would delete.",
                "id",
                true,
            ),
            one(
                "users_remove_preview",
                "What users_remove would delete for the user `id`, without deleting anything: \
                 their passkey and console session counts, instance roles (and those they are \
                 the last owner of), the apps acting for them and the tokens they hold. Only an \
                 admin can.",
                "id",
                true,
            ),
            Tool {
                name: "users_admin",
                description: "Make a person the platform's admin (`admin: true`) or a member \
                 (`admin: false`). Only an admin can; the last admin stays one.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "id": { "type": "string" }, "admin": { "type": "boolean" } },
                    "required": ["id", "admin"]
                }),
            },
            Tool {
                name: "instance_members",
                description: "Who belongs to an instance and with which role: owner (manages \
                 members), operator (writes and approves) or viewer (reads). Platform admins are \
                 owner everywhere and listed apart. For a member of the instance.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "instance": { "type": "string", "description": "The instance's id, such as incumbent-a." } },
                    "required": ["instance"]
                }),
            },
            Tool {
                name: "instance_member_set",
                description: "Give a person a role on an instance (owner, operator or viewer), \
                 or remove them (none). Only an owner of the instance or a platform admin can; \
                 the last owner stays one unless the platform has an admin.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "instance": { "type": "string" },
                        "person": { "type": "string", "description": "The person's user id." },
                        "role": { "type": "string", "enum": ["owner", "operator", "viewer", "none"] }
                    },
                    "required": ["instance", "person", "role"]
                }),
            },
            Tool {
                name: "apps_cleanup",
                description: "Plan a clean-up of the apps acting for people (an admin only). \
                 With no arguments, answers each app rolled up from its clients and service \
                 users, and a suggestion: `remove` (acting for no one) and `maybe_remove` \
                 (earlier sign-ins of Pigeon for iOS). With `remove` (grant ids: service users) \
                 and `assign` ([{id, app}], `app` a known app's key or `own`), lists exactly what \
                 would change and asks the person's approval on the console's Approvals tab; \
                 nothing changes until apps_cleanup_apply.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "remove": { "type": "array", "items": { "type": "string" } },
                        "assign": { "type": "array", "items": {
                            "type": "object",
                            "properties": { "id": { "type": "string" }, "app": { "type": "string" } },
                            "required": ["id", "app"]
                        } }
                    }
                }),
            },
            one(
                "apps_cleanup_apply",
                "Apply an approved apps_cleanup plan (`plan`: its approval id), once: re-reads \
                 the apps, refuses if any listed one changed since, then removes and assigns \
                 exactly as listed.",
                "plan",
                true,
            ),
            Tool {
                name: "users_rename",
                description: "Change a user's display name.",
                input_schema: json!({
                    "type": "object",
                    "properties": { "id": { "type": "string" }, "name": { "type": "string" } },
                    "required": ["id", "name"]
                }),
            },
        ]
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(self.run(cx, tool, args))
    }

    fn write_check<'a>(&'a self, cx: &'a Context<'a>, w: &'a Write<'a>) -> Call<'a> {
        Box::pin(async move {
            self.write_rule(cx.env, w).await?;
            // Removing a person: the dialog lists what goes, read now ([`removal_lines`]).
            if w.action.id == "user-remove" {
                let r = directory(cx.env, "users.removal", json!({ "id": w.text() })).await?;
                if r["user"]["kind"] != "standard" {
                    return Err(bad("no such person"));
                }
                return Ok(json!({ "change": removal_lines(&r) }));
            }
            // Disconnecting an app: the dialog lists each client that goes, read now.
            if w.action.id == "app-group-disconnect" {
                let rows = directory(cx.env, "apps.grants", json!({})).await?;
                let grants: Vec<crate::delegates::Grant> = rows
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(crate::delegates::Grant::from_row)
                    .collect();
                let apps = crate::delegates::group(&grants);
                let app = crate::delegates::app_with(&apps, w.text())
                    .ok_or_else(|| bad("no such app"))?;
                let asked: Vec<String> = w.change["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect();
                return Ok(json!({ "change": disconnect_lines(app, &asked) }));
            }
            Ok(Value::Null)
        })
    }

    fn write_make<'a>(&'a self, cx: &'a Context<'a>, w: &'a Write<'a>) -> Call<'a> {
        Box::pin(self.write(cx.env, w))
    }
}

/// One or two uppercase letters for `name`: the first letters of its first and last words.
pub fn initials(name: &str) -> String {
    crate::console::initials(name)
}

/// The `users_people` answer from the Directory's raw rows: `users` (all kinds), `links`
/// (`service_user_id`, `standard_user_id`), `passkeys` (id, user_id, name, created_at,
/// last_used_at only), `clients` (the service user ids that have an OAuth client) and
/// `admins` (the admins' ids). Only
/// standard users are listed, oldest first; service users linked to no one are counted.
/// `grants` (`crate::delegates`) adds each person's `apps`, rolled up one per real app, and
/// `unassigned_apps`, those acting for no one; `acting_for_me` stays one per service user.
pub fn people(
    users: &[User],
    links: &[Value],
    passkeys: &[Value],
    clients: &[String],
    admins: &[String],
    grants: &[crate::delegates::Grant],
) -> Value {
    let apps = crate::delegates::group(grants);
    let linked_to = |service: &str| {
        links
            .iter()
            .find(|l| l["service_user_id"] == service)
            .and_then(|l| l["standard_user_id"].as_str())
    };
    let mut standard: Vec<&User> = users.iter().filter(|u| u.kind == "standard").collect();
    standard.sort_by_key(|u| u.created_at);
    let list: Vec<Value> = standard
        .iter()
        .map(|p| {
            let keys: Vec<Value> = passkeys
                .iter()
                .filter(|k| k["user_id"] == p.id.as_str())
                .map(|k| {
                    json!({
                        "id": k["id"], "name": k["name"],
                        "created_at": k["created_at"], "last_used_at": k["last_used_at"],
                    })
                })
                .collect();
            let acting: Vec<Value> = users
                .iter()
                .filter(|u| u.kind == "service" && linked_to(&u.id) == Some(p.id.as_str()))
                .map(|u| {
                    let kind = if clients.contains(&u.id) {
                        "app"
                    } else {
                        "service"
                    };
                    json!({ "id": u.id, "name": u.name, "kind": kind, "added_ms": u.created_at })
                })
                .collect();
            json!({
                "id": p.id, "name": p.name, "initials": initials(&p.name), "picture": null,
                "role": if admins.contains(&p.id) { "Admin" } else { "Person" },
                "admin": admins.contains(&p.id), "added_ms": p.created_at,
                "passkeys": keys, "acting_for_me": acting,
                "apps": apps.iter().filter(|a| a["person"] == p.id.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    let unlinked = users
        .iter()
        .filter(|u| u.kind == "service" && linked_to(&u.id).is_none())
        .count();
    let unassigned: Vec<&Value> = apps.iter().filter(|a| a["person"].is_null()).collect();
    json!({ "people": list, "unlinked": unlinked, "unassigned_apps": unassigned })
}
