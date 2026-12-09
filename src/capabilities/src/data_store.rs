//! The `data` capability: an instance's unified data store, lite tier (docs/plans/email.md,
//! "Tiers"; docs/plans/data-worker.md). The record enables it with
//! `data = {tier = "lite"}`; an instance plan makes its bucket, D1 and data Worker
//! (`instances::data_plan`). Core reaches the Data Worker through signed contract ops with the
//! instance's `DATA_KEY`, after the checks of data-worker.md decision 3.

use pigeon_ingest::catalog_cleanup::{self, Command, Status};
use pigeon_ingest::datastore::{self, CallRequest, DataCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker::{Env, Error, Result};

use crate::catalogue::Placement;
use crate::instances::record::{AccountRef, CapabilitySettings, Instance};
use crate::users::directory;

/// The capability's name in the catalogue and a record's `capabilities`.
pub const NAME: &str = "data";
/// Historical, signed IMAP backfill runs in the instance's Data Worker.
pub const MAIL_IMPORT: &str = "data-ingest-email";

pub fn mail_import_enabled(record: &Instance) -> bool {
    enabled(record) && record.capabilities.contains_key(MAIL_IMPORT)
}

/// Optional linked OAuth grants used only when the Data backup is configured.
pub const BACKUP_SCOPES: &str = "data backup";

pub fn backup(record: &Instance) -> Option<&Backup> {
    settings(record)?.backup.as_ref()
}

/// The approved Jobs audit bucket, distinct from this Data store and its site buckets.
pub fn data_jobs_audit_bucket(record: &Instance) -> Option<&str> {
    let bucket = crate::jobs_audit::configured_bucket(record)?;
    (crate::jobs_audit::bucket_ok(bucket)
        && bucket != store_name(record)
        && !record.sites.iter().any(|site| site.bucket == bucket))
    .then_some(bucket)
}

/// Verify that a Data Worker may bind its approved same-account Jobs bucket. The caller supplies
/// the account that will run the Worker, using the instance's existing plan permissions.
pub async fn verify_data_jobs_audit<'a>(
    account: &pigeon_core::Account,
    record: &'a Instance,
) -> Result<&'a str> {
    let bucket = data_jobs_audit_bucket(record).ok_or_else(|| {
        Error::RustError("Configure a separate approved Jobs audit bucket first.".into())
    })?;
    if let AccountRef::Linked { account_id } = &record.account
        && account_id.as_deref() != Some(account.id.as_str())
    {
        return Err(Error::RustError(
            "The linked Jobs audit account does not match the instance.".into(),
        ));
    }
    let target = pigeon_core::r2::Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    if !pigeon_core::r2::bucket_exists(account, &target).await?
        || pigeon_core::r2::require_private_bucket(account, &target)
            .await
            .is_err()
    {
        return Err(Error::RustError(
            "Could not verify the approved Jobs audit bucket is private.".into(),
        ));
    }
    Ok(bucket)
}

/// The Jobs audit bucket used by a linked backup. Existing home backups keep their behavior.
pub fn backup_audit_bucket(record: &Instance) -> Option<&str> {
    if record.account == AccountRef::Home || backup(record).is_none() {
        return None;
    }
    data_jobs_audit_bucket(record)
}

/// The Jobs audit bucket that holds the Data export's progress and report: the instance's
/// approved Jobs bucket whenever the record names `data.export`, with or without a backup.
pub fn export_audit_bucket(record: &Instance) -> Option<&str> {
    if record.account == AccountRef::Home || export(record).is_none() {
        return None;
    }
    data_jobs_audit_bucket(record)
}

/// Mail audits use the same approved Jobs destination as other linked Data work.
pub fn mail_import_audit_bucket(record: &Instance) -> Option<&str> {
    if record.account == AccountRef::Home || !mail_import_enabled(record) {
        return None;
    }
    crate::jobs_audit::configured_bucket(record)
}

/// Where the store is backed up: a Backblaze B2 bucket of its own (ingest.md decision 10), by
/// its S3 endpoint and region. The key is a Secrets Store secret the person sets
/// ([`b2_slot`]), never in the record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    /// Such as `pigeon-backup-pigeon-data`.
    pub bucket: String,
    /// Such as `https://s3.eu-central-003.backblazeb2.com`.
    pub endpoint: String,
    /// Such as `eu-central-003`.
    pub region: String,
}

/// The record's `data.export` (docs/plans/data-export.md): the B2 bucket the store is copied
/// into once, as real files, its endpoint and region, what the run does (`dry_run` or `run`),
/// and its `round` (a new round is a new run of the same mode). The key is a Secrets Store
/// secret the person sets ([`export_slot`]), never in the record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Export {
    /// Such as `example-export-bucket`.
    pub bucket: String,
    /// Such as `https://s3.eu-central-003.backblazeb2.com`.
    pub endpoint: String,
    /// Such as `eu-central-003`.
    pub region: String,
    pub mode: pigeon_ingest::export::Mode,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub round: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The record's `data.export`, when it names one.
pub fn export(record: &Instance) -> Option<&Export> {
    settings(record)?.export.as_ref()
}

/// Whether the store runs work on its backup queue: a B2 backup, or an export, which runs on
/// that queue and keeps its B2 key in the linked Secrets Store
/// (docs/plans/data-export.md). Either needs the queues read, the backup scopes and the store.
pub fn queued(record: &Instance) -> bool {
    backup(record).is_some() || export(record).is_some()
}

/// The Data Worker's `EXPORT` binding for the record's export: its bucket, mode and generation.
pub fn export_binding(record: &Instance) -> Option<pigeon_ingest::export::Binding> {
    export(record).map(|e| {
        pigeon_ingest::export::Binding::new(&e.bucket, &e.endpoint, &e.region, e.mode, e.round)
    })
}

/// The Secrets Store secret holding the export bucket's B2 key: `DATA_B2X_{STORE}`, or
/// `{STORE}_B2_EXPORT_KEY` for a store with its own name, beside [`b2_slot`]'s. Neither form is
/// any store's backup slot (`DATA_B2_…`, `…_B2_KEY`).
pub fn export_slot(record: &Instance) -> String {
    export_slot_for(&store_name(record), overridden(record))
}

/// [`export_slot`] of a store named `store`, `overridden` when it carries a name of its own.
pub fn export_slot_for(store: &str, overridden: bool) -> String {
    let upper = slot_word(store);
    if overridden {
        format!("{upper}_B2_EXPORT_KEY")
    } else {
        format!("DATA_B2X_{upper}")
    }
}

/// The record's `data.dehydrate` (docs/plans/data-dehydrate.md): the state, when it began,
/// and the verify run that proved the backup (`verified`, `dehydrated`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Dehydrate {
    pub state: pigeon_ingest::dehydrate::State,
    /// When the store was frozen, ms since the epoch.
    pub since_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<DehydrateReport>,
}

/// The verify run a `verified` or `dehydrated` record rests on: its generation and its report's
/// digest; once dehydrated, also where its manifest is in B2.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DehydrateReport {
    pub generation: String,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<pigeon_ingest::dehydrate::ManifestRef>,
}

/// The record's `data.dehydrate`, when the store is being dehydrated.
pub fn dehydrate(record: &Instance) -> Option<&Dehydrate> {
    settings(record)?.dehydrate.as_ref()
}

/// The Data Worker's dehydrate binding for the record (`pigeon_ingest::dehydrate::Binding`).
pub fn dehydrate_binding(record: &Instance) -> Option<pigeon_ingest::dehydrate::Binding> {
    dehydrate(record).map(|d| pigeon_ingest::dehydrate::Binding::of(d.state))
}

/// Whether the store refuses writes: frozen, verified or dehydrated.
pub fn frozen(record: &Instance) -> bool {
    dehydrate(record).is_some()
}

/// Why a person's record edit may not make this change to `data.dehydrate`, if it may not.
/// A person freezes (none to `frozen`) and unfreezes (removes it) with their passkey; only a
/// verify run sets `verified` (`dehydrate_system_problem`) and only the approved deletion
/// sets `dehydrated`; once dehydrated it stays, since the R2 bucket is gone. Freezing is also
/// refused while work is unfinished (`dehydrate_freeze_refusal`).
pub fn dehydrate_edit_problem(current: Option<&Instance>, next: &Instance) -> Option<String> {
    use pigeon_ingest::dehydrate::State;
    let was = current.and_then(dehydrate);
    let now = dehydrate(next);
    if was == now {
        return None;
    }
    if was.is_some_and(|d| d.state == State::Dehydrated) {
        return Some(
            "data.dehydrate is dehydrated: the R2 bucket is deleted, so the store cannot be \
             unfrozen or changed (restore from B2 is a later tool)"
                .into(),
        );
    }
    match now {
        None => None,
        Some(d) if d.state == State::Frozen && d.report.is_none() => None,
        Some(d) if d.state == State::Frozen => {
            Some("a frozen data.dehydrate carries no report: a verify run records it".into())
        }
        Some(_) => Some(
            "only a verify run sets data.dehydrate to verified, and only the approved deletion \
             sets it to dehydrated: propose frozen to freeze, or remove it to unfreeze"
                .into(),
        ),
    }
}

/// Whether a record edit freezes the store: `data.dehydrate` set where it was not.
pub fn freezes(current: Option<&Instance>, next: &Instance) -> bool {
    current.and_then(dehydrate).is_none() && dehydrate(next).is_some()
}

/// The refusal to freeze while work is unfinished, naming each piece of work.
pub fn dehydrate_freeze_refusal(unfinished: &[String]) -> Option<String> {
    (!unfinished.is_empty()).then(|| {
        format!(
            "the Data store cannot be frozen while work is unfinished: {}. Let it finish or \
             stop it, then freeze again",
            unfinished.join("; ")
        )
    })
}

/// Why the platform's own write of `data.dehydrate` (`instance.dehydrate_save`) is not one it
/// may make, if it is not: only `data.dehydrate` changes, the version stays, and the change is
/// `frozen` to `verified` (a verify run with its report), `verified` to `frozen` (its report
/// is no longer fresh) or `verified` to `dehydrated` (the approved deletion, with its manifest).
pub fn dehydrate_system_problem(current: &Instance, next: &Instance) -> Option<String> {
    use pigeon_ingest::dehydrate::State;
    let mut same = next.clone();
    if let (Some(a), Some(b)) = (
        same.capabilities.get_mut(NAME),
        current.capabilities.get(NAME),
    ) {
        a.dehydrate = b.dehydrate.clone();
    }
    if &same != current {
        return Some("only data.dehydrate may change".into());
    }
    let (Some(was), Some(now)) = (dehydrate(current), dehydrate(next)) else {
        return Some("the store is not being dehydrated".into());
    };
    if was.since_ms != now.since_ms {
        return Some("the frozen-since time may not change".into());
    }
    let ok = match (was.state, now.state) {
        (State::Frozen, State::Verified) => now
            .report
            .as_ref()
            .is_some_and(|r| r.manifest.is_none() && !r.digest.is_empty()),
        (State::Verified, State::Frozen) => now.report.is_none(),
        (State::Verified, State::Dehydrated) => match (&was.report, &now.report) {
            (Some(a), Some(b)) => {
                a.generation == b.generation && a.digest == b.digest && b.manifest.is_some()
            }
            _ => false,
        },
        _ => false,
    };
    (!ok).then(|| {
        format!(
            "data.dehydrate may not move from {} to {} this way",
            was.state.as_str(),
            now.state.as_str()
        )
    })
}

/// `record` with `data.dehydrate` set to `to`; the rest as it is.
pub fn with_dehydrate(record: &Instance, to: Option<Dehydrate>) -> Instance {
    let mut next = record.clone();
    if let Some(s) = next.capabilities.get_mut(NAME) {
        s.dehydrate = to;
    }
    next
}

/// The record's `data` settings, when it enables the store.
pub fn settings(record: &Instance) -> Option<&CapabilitySettings> {
    record.capabilities.get(NAME)
}

/// The approved external storage location the data store's read tools also read
/// (`data.read`), when the record enables the store and names one.
pub fn read(record: &Instance) -> Option<&crate::data_read::scope::Profile> {
    settings(record).and_then(|s| s.read.as_ref())
}

/// Whether the record enables the data store.
pub fn enabled(record: &Instance) -> bool {
    settings(record).is_some()
}

/// Whether capability `name` is planned by the data plan (`instances::data_plan`), never by
/// the capability Workers' (M5) steps: Data, Data Email and historical IMAP backfill.
pub fn planned_apart(name: &str) -> bool {
    matches!(name, NAME | MAIL_IMPORT) || name == crate::email::NAME
}

/// Where the data store runs for `record` (docs/plans/linked-data.md): on home in its own
/// Worker, `pigeon-data`, always; on a linked instance what its record says, `own_worker`
/// unless set.
pub fn placement(record: &Instance) -> Placement {
    if record.account == AccountRef::Home {
        return Placement::OwnWorker;
    }
    settings(record)
        .and_then(|s| s.placement)
        .unwrap_or(Placement::OwnWorker)
}

/// Whether the store runs inline, in the instance's own Worker (a linked instance only).
pub fn inline(record: &Instance) -> bool {
    placement(record) == Placement::Inline
}

/// The Worker that runs the store, receives the zone's mail and answers `/data/call`: the
/// store's own (`{instance}-data`, `pigeon-data` on home), or inline the instance's Worker
/// (`None` when the record names none).
pub fn worker(record: &Instance) -> Option<String> {
    match placement(record) {
        Placement::OwnWorker => Some(store_name(record)),
        Placement::Inline => record.worker.clone(),
    }
}

/// What is wrong with where `record` places the store and its mail, each as `(path, message)`
/// with its path under `data`: inline without an instance Worker; a large-file publisher where
/// none can run, or both kinds; `email` or mail import placed anywhere but where `data` runs;
/// linked backups without Jobs audit. `data`'s rules ([`OPTIONS`]) answer them.
pub fn placement_problems(record: &Instance) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let Some(s) = settings(record) else {
        return out;
    };
    if inline(record) && record.worker.is_none() {
        out.push((
            "placement",
            "The data store runs inline in the instance's own Worker, and the record names \
             none: choose own_worker, or give the instance a worker."
                .into(),
        ));
    }
    let nowhere = record.account == AccountRef::Home || inline(record);
    if let Some(fingerprint) = s.multipart_publisher.as_deref() {
        if !pigeon_ingest::managed_destination::digest(fingerprint) {
            out.push(("multipart_publisher", "Data multipart publishing requires the credential's lowercase SHA-256 fingerprint.".into()));
        }
        if nowhere {
            out.push((
                "multipart_publisher",
                "Multipart publishing requires a linked Data Worker on its own Worker.".into(),
            ));
        }
    }
    if s.multipart_mint {
        if s.multipart_publisher.is_some() {
            out.push(("multipart_mint", "Choose one multipart publisher: a minted one (data.multipart_mint) or your own key (data.multipart_publisher).".into()));
        }
        if nowhere {
            out.push((
                "multipart_mint",
                "Multipart publishing requires a linked Data Worker on its own Worker.".into(),
            ));
        }
    }
    if let Some(e) = crate::email::settings(record)
        && let Some(p) = e.placement
        && p != placement(record)
    {
        out.push((
            "placement",
            format!(
                "Email runs where the data store runs ({}): leave its placement out, or make it \
                 the same.",
                placement(record).as_str()
            ),
        ));
    }
    if let Some(import) = record.capabilities.get(MAIL_IMPORT)
        && let Some(p) = import.placement
        && p != placement(record)
    {
        out.push((
            "placement",
            "Historical mail import runs where Data runs. Leave its placement unset or match Data."
                .into(),
        ));
    }
    if record.account != AccountRef::Home
        && s.backup.is_some()
        && backup_audit_bucket(record).is_none()
    {
        out.push((
            "backup",
            "A linked Data backup requires a separate approved Jobs audit bucket.".into(),
        ));
    }
    out
}

// ---- Capability options (docs/plans/capability-options.md, phase 5): large-file uploads. ----
// The large-file part of `data`'s declaration ([`OPTIONS`]), beside its placement.

/// Large-file uploads (docs/plans/multipart-enable.md), one choice of three: off; pigeon mints
/// the publisher key (`multipart_mint`); or the person provides one (the credential below),
/// whose fingerprint the drawer writes at `multipart_publisher` from what saving it answered,
/// never typed. No mode writes both, and `data`'s rule refuses a record that holds both.
pub const MULTIPART_SETTINGS: &[crate::console::options::Setting] = {
    use crate::console::options::{Mode, Put, PutValue, hint, modes};
    &[hint(
        modes(
            "multipart",
            "Large-file uploads",
            &[
                Mode {
                    value: "off",
                    label: "Off",
                    hint: "Ingest skips objects over 16 MiB.",
                    writes: &[
                        Put {
                            path: "multipart_mint",
                            value: PutValue::Absent,
                        },
                        Put {
                            path: "multipart_publisher",
                            value: PutValue::Absent,
                        },
                    ],
                    credentials: &[],
                },
                Mode {
                    value: "mint",
                    label: "Pigeon mints the key",
                    hint: "Pigeon mints one R2 token on the Data bucket only, as a step of a plan \
                           you approve; this needs the link's Account API Tokens Write scope.",
                    writes: &[
                        Put {
                            path: "multipart_mint",
                            value: PutValue::True,
                        },
                        Put {
                            path: "multipart_publisher",
                            value: PutValue::Absent,
                        },
                    ],
                    credentials: &[],
                },
                Mode {
                    value: "own",
                    label: "I provide a key",
                    hint: "Save your key below with your passkey; approving this change then binds \
                           its fingerprint, and the Data plan uses it.",
                    writes: &[
                        Put {
                            path: "multipart_mint",
                            value: PutValue::Absent,
                        },
                        Put {
                            path: "multipart_publisher",
                            value: PutValue::Answer {
                                tool: crate::ingest::multipart::CHECK,
                                at: "saved_fingerprint",
                            },
                        },
                    ],
                    credentials: &["multipart"],
                },
            ],
        ),
        "Objects over 16 MiB, written in parts with a key scoped to the Data bucket.",
    )]
};

/// The manual large-file key: checked against the Data bucket only and stored in the linked
/// Secrets Store; the canary verifies it once the Data plan binds it.
pub const MULTIPART_CONNECTIONS: &[crate::console::options::Connection] =
    &[crate::console::options::Connection::Credential(
        crate::console::options::Credential {
            id: "multipart",
            label: "Large-file key",
            scope: "R2 Object Read & Write, the Data bucket only",
            input: crate::console::options::Input::Pair {
                sep: ":",
                first: "Access key ID",
                second: "Secret access key",
            },
            shown_if: None,
            status: crate::console::options::Probe {
                tool: crate::ingest::multipart::CHECK,
                at: "state",
                states: &[
                    ("verified", crate::console::options::State::Verified),
                    ("saved", crate::console::options::State::Saved),
                    (
                        "failed",
                        crate::console::options::State::NeedsAction(
                            "The large-file canary failed. Replace the key.",
                        ),
                    ),
                ],
            },
            set: crate::ingest::multipart::SET_KEY,
            verify: Some(crate::ingest::multipart::CHECK),
            held: None,
            offers: &[],
        },
    )];

fn placement_rule(record: &Instance) -> Vec<crate::console::options::Problem> {
    placement_problems(record)
        .into_iter()
        .chain(own_field_problems(record))
        .chain(store_name_problems(record))
        .map(|(path, message)| crate::console::options::Problem {
            capability: NAME.into(),
            path: path.into(),
            message,
        })
        .collect()
}

/// `data`'s cross-field rules, and its own fields' (tier, backup).
pub const RULES: &[crate::console::options::Rule] = &[placement_rule];

/// The tier the record names, `lite` unless set.
pub fn tier(record: &Instance) -> Option<&str> {
    settings(record).map(|s| s.tier.as_deref().unwrap_or(datastore::TIER_LITE))
}

/// The store's name: bucket, D1 database and data Worker. The one place every caller learns
/// it: the record's `data.store` when `data.store_override` sets it (a linked instance with its
/// own Worker only, [`store_override`]), else the derived `{instance}-data` (`pigeon-data` on
/// home, `datastore::store_name`).
pub fn store_name(record: &Instance) -> String {
    store_override(record)
        .map(str::to_owned)
        .unwrap_or_else(|| derived_store_name(record))
}

/// The name the store has without an override: `{instance}-data`, `pigeon-data` on home.
pub fn derived_store_name(record: &Instance) -> String {
    datastore::store_name(&record.id, record.account == AccountRef::Home)
}

/// The record's own store name, when `data.store_override` sets one that the store may carry:
/// never on home, never inline (docs/plans/linked-data.md, "The store's name"). A record that
/// breaks those rules is refused ([`store_name_problems`]), so a plan never sees it.
pub fn store_override(record: &Instance) -> Option<&str> {
    let s = settings(record)?;
    if !s.store_override || record.account == AccountRef::Home || inline(record) {
        return None;
    }
    // The derived name spelled out with the override changes nothing: its slots, audit bucket
    // and proof stay those of a store without a name of its own.
    s.store
        .as_deref()
        .filter(|name| *name != derived_store_name(record))
}

/// Whether the record's store carries a name of its own ([`store_override`]). Its key slots
/// are then named after the store (`{STORE}_B2_KEY`, `{STORE}_PUBLISH_…`).
pub fn overridden(record: &Instance) -> bool {
    store_override(record).is_some()
}

/// The longest store name: room for `-backup-dlq`, the longest name made from it, within 63
/// characters, and for its publisher slots (`{STORE}_PUBLISH_` and 24 more) in the Secrets
/// Store.
pub const STORE_NAME_MAX: usize = 52;

/// Why `name` cannot be a store's own name, if it cannot: lowercase letters, digits and `-`,
/// 3 to [`STORE_NAME_MAX`] characters, no `-` at either end, and nothing of the platform's
/// (`pigeon-data`, or anything starting `pigeon-`).
pub fn store_name_invalid(name: &str) -> Option<String> {
    let chars_ok = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !(3..=STORE_NAME_MAX).contains(&name.len())
        || !chars_ok
        || name.starts_with('-')
        || name.ends_with('-')
    {
        return Some(format!(
            "The data store's name \"{name}\" must be 3 to {STORE_NAME_MAX} characters of lowercase letters, digits and dashes, not starting or ending with a dash."
        ));
    }
    if name.starts_with("pigeon-") {
        return Some(format!(
            "The data store's name \"{name}\" is the platform's: a store's own name never starts with pigeon-."
        ));
    }
    None
}

/// What is wrong with the record's `data.store` and `data.store_override`, each as
/// `(path, message)`.
fn store_name_problems(record: &Instance) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let Some(s) = settings(record) else {
        return out;
    };
    let derived = derived_store_name(record);
    if s.store_override {
        if record.account == AccountRef::Home {
            out.push((
                "store_override",
                "The home instance's data store is always pigeon-data: it takes no store_override."
                    .into(),
            ));
        } else if inline(record) {
            out.push((
                "store_override",
                "An inline data store runs in the instance's own Worker, so its name cannot be \
                 overridden: place it in its own Worker (own_worker) to set store_override."
                    .into(),
            ));
        }
        match s.store.as_deref() {
            None => out.push((
                "store",
                "store_override is set but data.store is missing: name the store, or remove store_override.".into(),
            )),
            Some(name) if name != derived => {
                if let Some(why) = store_name_invalid(name) {
                    out.push(("store", why));
                }
            }
            Some(_) => {}
        }
    } else if let Some(name) = s.store.as_deref()
        && name != derived
    {
        out.push((
            "store",
            format!(
                "The data store \"{name}\" should be \"{derived}\", named after the instance; set store_override to keep another name."
            ),
        ));
    }
    out
}

/// The Secrets Store secret holding the B2 key of the store's backup, `KEY_ID:APPLICATION_KEY`:
/// `DATA_B2_{STORE}`, such as `DATA_B2_PIGEON_DATA`; for a store with its own name
/// ([`overridden`]) `{STORE}_B2_KEY`, such as `SPACE_TENANT_A_DATA_B2_KEY`.
pub fn b2_slot(record: &Instance) -> String {
    b2_slot_for(&store_name(record), overridden(record))
}

/// The backup key's slot for the store named `store` ([`b2_slot`]), `overridden` when the
/// store carries a name of its own. The two forms never meet: a derived store name ends in
/// `-data`, so `DATA_B2_…` ends in `_DATA`, and the other ends in `_KEY`.
pub fn b2_slot_for(store: &str, overridden: bool) -> String {
    let upper = slot_word(store);
    if overridden {
        format!("{upper}_B2_KEY")
    } else {
        format!("DATA_B2_{upper}")
    }
}

/// `store` as a Secrets Store word: upper case, `-` as `_`. One to one, since a store name has
/// no `_`.
pub fn slot_word(store: &str) -> String {
    store.to_ascii_uppercase().replace('-', "_")
}

/// The Directory keys of the store's signing key and Worker URL, as the ingest capability reads
/// them (`data_key:{instance}`, `data_url:{instance}`).
pub fn key_setting(instance: &str) -> String {
    format!("data_key:{instance}")
}
pub fn url_setting(instance: &str) -> String {
    format!("data_url:{instance}")
}

fn valid_bucket(name: &str) -> bool {
    (3..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// What is wrong with the data store's own fields on `record`, each as `(path, message)`: a
/// tier not built, a bad backup. A field on another capability is the placement check's
/// (`console::options::misplaced`).
pub fn own_field_problems(record: &Instance) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let Some(s) = settings(record) else {
        return out;
    };
    if let Some(t) = &s.tier
        && !datastore::TIERS.contains(&t.as_str())
    {
        out.push((
            "tier",
            format!("The data store's tier \"{t}\" is not built yet: only \"lite\" is."),
        ));
    }
    if let Some(d) = &s.dehydrate {
        out.extend(
            dehydrate_problems(record, d)
                .into_iter()
                .map(|m| ("dehydrate", m)),
        );
    }
    if let Some(e) = &s.export {
        out.extend(
            export_problems(record, e)
                .into_iter()
                .map(|m| ("export", m)),
        );
    }
    if let Some(b) = &s.backup {
        if !valid_bucket(&b.bucket) {
            out.push((
                "backup",
                "The data store's backup bucket is not a B2 bucket name.".into(),
            ));
        }
        let host = b.endpoint.strip_prefix("https://").unwrap_or_default();
        if host.is_empty()
            || host.contains('/')
            || !host.ends_with(".backblazeb2.com")
            || !host.contains(&format!(".{}.", b.region))
        {
            out.push((
                "backup",
                "The data store's backup endpoint is `https://s3.<region>.backblazeb2.com`, \
                 with the backup's region."
                    .into(),
            ));
        }
    }
    out
}

/// What is wrong with `data.export`: a B2 bucket name and endpoint like a backup's, another
/// bucket than the backup's when there is one, and the Jobs audit and own Worker it runs on.
/// It needs no backup: the plan makes the store's backup queue for the export alone.
fn export_problems(record: &Instance, e: &Export) -> Vec<String> {
    let mut out = Vec::new();
    if !valid_bucket(&e.bucket) {
        out.push("The export bucket is not a B2 bucket name.".into());
    }
    let host = e.endpoint.strip_prefix("https://").unwrap_or_default();
    if host.is_empty() || host.contains('/') || host != format!("s3.{}.backblazeb2.com", e.region) {
        out.push(
            "The export endpoint is `https://s3.<region>.backblazeb2.com`, with the export's \
             region."
                .into(),
        );
    }
    if backup(record).is_some_and(|b| b.bucket == e.bucket) {
        out.push("The export needs a bucket of its own, not the backup's.".into());
    }
    if record.account == AccountRef::Home {
        out.push("The home instance's data store is not exported this way.".into());
    } else if export_audit_bucket(record).is_none() {
        out.push("The export needs the instance's Jobs audit bucket for its report.".into());
    }
    if inline(record) {
        out.push("The export needs the store in a Worker of its own (own_worker).".into());
    }
    if record.account != AccountRef::Home && crate::instances::tenancy::linked_id(record).is_none()
    {
        out.push("The export needs the instance's linked account.".into());
    }
    out
}

/// What is wrong with `data.dehydrate` itself: it needs a B2 backup and the linked instance's
/// Jobs audit bucket (the report's home), and the store in a Worker of its own; `verified` and
/// `dehydrated` carry their report, and `dehydrated` its manifest.
fn dehydrate_problems(record: &Instance, d: &Dehydrate) -> Vec<String> {
    use pigeon_ingest::dehydrate::State;
    let mut out = Vec::new();
    if backup(record).is_none() {
        out.push("Dehydrating needs the store's B2 backup (data.backup).".into());
    }
    if record.account == AccountRef::Home {
        out.push("The home instance's data store is never dehydrated.".into());
    } else if backup(record).is_some() && backup_audit_bucket(record).is_none() {
        out.push("Dehydrating needs the instance's Jobs audit bucket for its report.".into());
    }
    if inline(record) {
        out.push("Dehydrating needs the store in a Worker of its own (own_worker).".into());
    }
    match (d.state, &d.report) {
        (State::Frozen, None) => {}
        (State::Frozen, Some(_)) => {
            out.push("A frozen data.dehydrate carries no report.".into());
        }
        (State::Verified, Some(r)) if r.manifest.is_none() => {}
        (State::Dehydrated, Some(r)) if r.manifest.is_some() => {}
        (state, _) => out.push(format!(
            "A {} data.dehydrate carries its verify run's report{}.",
            state.as_str(),
            if state == State::Dehydrated {
                " and manifest"
            } else {
                ""
            }
        )),
    }
    if d.report
        .as_ref()
        .is_some_and(|r| !pigeon_ingest::dehydrate::valid_generation(&r.generation))
    {
        out.push("The dehydrate report's generation is not a verify run's.".into());
    }
    out
}

/// The setup steps an instance without a ready store is told.
pub const SETUP: &str = "To set it up: add `\"data\": {\"tier\": \"lite\"}` (and \
`\"email\": {}` inside it for mail) to the instance's record with `instance_propose`, approve it \
with your passkey, then `instance_plan` and `instance_apply` (docs/plans/email.md).";

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

/// The data Worker's URL and key for `record`, after data-worker.md decision 3's checks in
/// order: the record enables the store; the Worker has been deployed (its key and URL are in
/// the Directory). Either placement (docs/plans/linked-data.md) keeps the same two settings:
/// the URL is the workers.dev address of whichever Worker runs the store.
pub async fn reach(env: &Env, record: &Instance) -> Result<(String, String)> {
    let id = &record.id;
    if !enabled(record) {
        return Err(bad(format!(
            "the data store is not set up for {id}. {SETUP}"
        )));
    }
    let setting = |k: String| async move {
        directory(env, "setting.get", serde_json::json!({ "key": k }))
            .await
            .map(|v| v.as_str().map(str::to_string))
    };
    let key = setting(key_setting(id)).await?;
    let url = setting(url_setting(id)).await?;
    match (url, key) {
        (Some(url), Some(key)) => Ok((url, key)),
        _ => Err(bad(format!(
            "the data Worker of {id} has not been deployed: run instance_plan and \
             instance_apply for it"
        ))),
    }
}

/// Sends read op `call` to `record`'s data Worker, signed with its `DATA_KEY`, and answers its
/// JSON. Refuses before sending what the Worker would refuse.
pub async fn call(env: &Env, record: &Instance, call: DataCall) -> Result<Value> {
    if let Some(why) = datastore::call_problem(&call) {
        return Err(bad(why));
    }
    let (url, key) = reach(env, record).await?;
    let body = serde_json::to_value(CallRequest {
        instance: record.id.clone(),
        call,
    })?;
    let now = worker::js_sys::Date::now() as i64;
    let text = crate::ingest::net::data_post(&url, datastore::CALL_PATH, &key, now, &body).await?;
    serde_json::from_str(&text).map_err(|_| bad("the data Worker's answer was not JSON"))
}

/// Sizes observed through the deployed Data Worker's database bindings.
pub(crate) async fn database_sizes(env: &Env, record: &Instance) -> Result<Value> {
    call(env, record, DataCall::DatabaseSizes).await
}

/// Bounded, aggregate-only diagnostics through the deployed Data Worker.
pub(crate) async fn database_stats(
    env: &Env,
    record: &Instance,
    table: Option<String>,
) -> Result<Value> {
    call(env, record, DataCall::DatabaseStats { table }).await
}

/// A default 404 from the Data Worker means this build predates the cleanup route.
pub(crate) async fn catalog_cleanup_status(
    env: &Env,
    record: &Instance,
    operation_id: Option<&str>,
) -> Result<Option<Status>> {
    catalog_cleanup_call(
        env,
        record,
        Command::Status {
            instance: record.id.clone(),
            operation_id: operation_id.map(str::to_string),
        },
    )
    .await
}

pub(crate) async fn start_catalog_cleanup(
    env: &Env,
    record: &Instance,
    operation_id: &str,
    tables: &[String],
) -> Result<Status> {
    let status = catalog_cleanup_call(
        env,
        record,
        Command::Start {
            instance: record.id.clone(),
            operation_id: operation_id.to_string(),
            tables: tables.to_vec(),
        },
    )
    .await?;
    status
        .filter(|status| status.operation_id.as_deref() == Some(operation_id))
        .ok_or_else(|| bad("The Data Worker did not confirm this approved catalog cleanup."))
}

async fn catalog_cleanup_call(
    env: &Env,
    record: &Instance,
    command: Command,
) -> Result<Option<Status>> {
    let (url, key) = reach(env, record).await?;
    let starting = matches!(command, Command::Start { .. });
    let body = serde_json::to_value(command)?;
    let send = || {
        let now = worker::js_sys::Date::now() as i64;
        crate::ingest::net::data_post_response(&url, catalog_cleanup::PATH, &key, now, &body)
    };
    let answer = send().await;
    // The Worker may have accepted the job before core lost the response.
    let (code, text) = match answer {
        Err(_) | Ok((500..=599, _)) if starting => send().await,
        outcome => outcome,
    }?;
    match code {
        200 => serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| bad("The Data Worker did not return catalog cleanup status.")),
        404 if serde_json::from_str::<Value>(&text).ok()
            == Some(serde_json::json!({"error": "not found"})) =>
        {
            Ok(None)
        }
        409 => Err(bad(crate::ingest::net::refusal_reason(&text)
            .unwrap_or_else(|| {
                "The Data Worker refused to start catalog cleanup.".into()
            }))),
        _ => Err(bad(format!(
            "Could not confirm catalog cleanup with the Data Worker ({code})."
        ))),
    }
}

/// The data store's own settings in its options: where it runs.
const SETTINGS: &[crate::console::options::Setting] = &[crate::console::options::placement(
    "Separate Worker runs the store as {instance}-data, or the name set in store with store_override; Inline inside the instance's own Worker.",
)];

/// A store name's shape, as the console checks it. A name of its own also keeps to
/// [`STORE_NAME_MAX`] and leaves `pigeon-` alone ([`store_name_invalid`]); a derived one,
/// spelled out, need not.
const STORE_PATTERN: crate::console::options::Pattern = crate::console::options::Pattern {
    regex: "^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$",
    check: crate::instances::record::label,
};

/// The store's own name and the override that lets it differ from `{instance}-data`
/// (docs/plans/linked-data.md, "The store's name").
const STORE_SETTINGS: &[crate::console::options::Setting] = {
    use crate::console::options::{hint, mono_max, optional, toggle};
    &[
        hint(
            optional(mono_max("store", "Store name", STORE_PATTERN, 63)),
            "The Worker, bucket and D1 database: {instance}-data unless set; set store_override to keep another name.",
        ),
        hint(
            toggle("store_override", "Keep another store name"),
            "Only before the store is first created: an existing store is never renamed.",
        ),
    ]
};

/// Where it runs, large-file uploads, then its name.
const ALL_SETTINGS: &[crate::console::options::Setting] = &[
    SETTINGS[0],
    MULTIPART_SETTINGS[0],
    STORE_SETTINGS[0],
    STORE_SETTINGS[1],
];

/// The data store's options (docs/plans/capability-options.md).
pub const OPTIONS: crate::console::options::Options = crate::console::options::Options {
    on: crate::console::options::On::Entry,
    effect: "Removes the data store from the record; its bucket and database stay in the account.",
    summary: &[crate::console::options::Summary::Value { path: "placement" }],
    settings: ALL_SETTINGS,
    connections: MULTIPART_CONNECTIONS,
    checks: &[],
    rules: RULES,
    attention: None,
};
