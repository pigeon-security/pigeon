//! Time-bound delegation of approvals (docs/plans/approval-delegation.md). The person, with their
//! passkey, lets one agent approve, without them, a few requests of one narrow shape: a
//! DigitalOcean `data_ingest_plan` run on one instance, through one connection, of an exact set
//! of keys, within limits on bytes, cost and time, until an expiry at most a day away, at most
//! [`MAX_USES`] times. Anything else still waits for the person.
//!
//! This module is pure: the Directory keeps grants and takes their uses; the approvals
//! capability proposes and uses them.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The approval kind a grant is proposed as, and approved with the person's passkey.
pub const KIND: &str = "approval_grant";
/// The only tools whose approvals may be delegated: the guard. Everything else is refused.
pub const ALLOWED_TOOLS: &[&str] = &["data_ingest_plan"];
/// The approval kind a delegated approval decides: an ingest run's plan.
pub const TARGET_KIND: &str = "ingest_run";
/// The only ingest adapter whose plans a grant covers.
pub const ADAPTER: &str = "digitalocean";
/// The longest a grant lasts: a day.
pub const MAX_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// The most uses one grant has.
pub const MAX_USES: u8 = 3;
/// The most exact keys one grant names.
pub const MAX_KEYS: usize = 1000;
/// The most estimated cost a grant allows per run, in US dollars.
pub const MAX_USD: f64 = 100.0;
/// Tools (by name prefix) that are never delegated, whatever [`ALLOWED_TOOLS`] says: refused by
/// name, so that a mistake there still cannot hand them over.
pub const NEVER: &[&str] = &[
    "data_archive_delete_",
    "instance_retire_",
    "deploy_token",
    "source_token",
    "passkeys_",
    "users_",
    "policy",
    "approvals_grant",
    "approvals_approve_delegated",
    "card",
    // Rewriting the source repository's whole history (docs/plans/history-rewrite.md): only
    // the owner's own passkey, ever.
    "source_history_rewrite_",
    // The owner's private privacy lists (docs/plans/privacy-lists.md): their passkey only.
    "privacy_exempt_",
    "privacy_terms_",
    "privacy_lists_apply",
    // Moving an instance to another Cloudflare account and each provider write of its zone
    // move (docs/plans/instance-account-move.md).
    "instance_account_move_",
    "zone_move_",
];
/// The approval kind of moving an instance between linked Cloudflare accounts, and of each
/// provider write of its zone move (docs/plans/instance-account-move.md): approved only by the
/// owner's own passkey, never under a grant.
pub const ACCOUNT_MOVE_KIND: &str = "account_move";
/// Approval kinds no grant ever approves, whatever its tool: checked on the target itself, so
/// a grant that names an allowed tool still cannot approve one of these.
pub const NEVER_KINDS: &[&str] = &[
    crate::history::KIND,
    crate::privacy::LIST_KIND,
    ACCOUNT_MOVE_KIND,
];

/// Whether an approval of `kind` is one that is never delegated.
pub fn never_kind(kind: &str) -> bool {
    NEVER_KINDS.contains(&kind)
}

/// What a grant lets the agent approve: one tool, on one instance, within its constraints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub tool: String,
    pub instance: String,
    /// The agent (service user) that may approve.
    pub grantee_id: String,
    pub constraints: IngestConstraints,
    /// When the grant ends, in ms since the epoch.
    pub expires_ms: i64,
    /// How many approvals it allows: 1 to [`MAX_USES`].
    pub uses: u8,
}

/// The exact shape of an ingest plan a grant covers: closed world, so a plan that sets anything
/// not named here does not match.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestConstraints {
    /// The connection the plan reads through.
    pub connection: String,
    /// The exact keys, sorted and distinct: the plan must read exactly this set.
    pub keys: Vec<String>,
    pub dry_run: bool,
    pub keep_archives: bool,
    /// The plan's `reopen_kept_archives`: None (off), `"true"` or `"all"`; must be equal.
    #[serde(default)]
    pub reopen_kept_archives: Option<String>,
    /// The most bytes a live run's cap may be.
    pub max_live_bytes: u64,
    /// The most a run's cost bound may be, in US dollars.
    pub max_usd: f64,
    /// The most minutes a run may last, when limited.
    #[serde(default)]
    pub max_minutes: Option<u16>,
    /// Whether a continuation of an earlier run is covered.
    #[serde(default)]
    pub allow_continuation: bool,
    /// The plan's ZIP inflation limit per archive tree, in GiB, when not the default; must be
    /// equal (None is the default).
    #[serde(default)]
    pub archive_inflated_gib: Option<u32>,
    /// The plan's limit per extracted member, in GiB, when not the default; must be equal.
    #[serde(default)]
    pub archive_member_gib: Option<u32>,
    /// The plan's `skip_over`, in bytes, when it skips large objects; must be equal.
    #[serde(default)]
    pub skip_over: Option<u64>,
    /// The plan's scratch, in GiB, when stated; must be equal.
    #[serde(default)]
    pub scratch_gib: Option<u32>,
}

/// A grant the person approved, as the Directory keeps it. Its id is its approval's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    /// The person who approved it, and whose approvals it stands in for.
    pub person_id: String,
    pub grantee_id: String,
    /// The agent's name when it was granted, for the person to read.
    #[serde(default)]
    pub grantee_name: String,
    pub spec: Spec,
    pub uses_left: u8,
    pub created_ms: i64,
    #[serde(default)]
    pub revoked_ms: Option<i64>,
    #[serde(default)]
    pub revoked_by: Option<String>,
    /// The approvals approved under it, in order.
    #[serde(default)]
    pub used: Vec<String>,
}

/// What a planned ingest run does, read from its approval's payload
/// (`pigeon_capabilities::ingest::delegation_facts`), for [`matches`].
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct IngestFacts {
    pub adapter: String,
    pub instance: String,
    pub connection: String,
    pub keys: Option<Vec<String>>,
    pub dry_run: bool,
    pub keep_archives: bool,
    pub reopen_kept_archives: Option<String>,
    pub max_live_bytes: Option<u64>,
    pub usd_bound: f64,
    pub max_minutes: Option<u16>,
    pub continuation: bool,
    pub extras: bool,
    pub archive_inflated_gib: Option<u32>,
    pub archive_member_gib: Option<u32>,
    pub skip_over: Option<u64>,
    pub scratch_gib: Option<u32>,
}

/// Whether `tool` is one that is never delegated.
pub fn never(tool: &str) -> bool {
    NEVER.iter().any(|p| tool.starts_with(p))
}

/// The keys as a grant keeps them: sorted and distinct.
pub fn normalize_keys(keys: &[String]) -> Vec<String> {
    let mut out = keys.to_vec();
    out.sort();
    out.dedup();
    out
}

/// The lowercase hex SHA-256 of the keys, one per line, in the order given: what the person
/// compares, instead of reading every key.
pub fn keys_digest(keys: &[String]) -> String {
    let digest = Sha256::digest(keys.join("\n").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn id_like(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Why `spec` may not be granted at `now_ms`, if it may not: an allowed tool, never a refused
/// one; a known shape; an expiry after now and at most a day away; 1 to 3 uses.
pub fn validate_spec(spec: &Spec, now_ms: i64) -> Result<(), String> {
    if never(&spec.tool) {
        return Err(format!(
            "`{}` is never delegated; it waits for the person's passkey",
            spec.tool
        ));
    }
    if !ALLOWED_TOOLS.contains(&spec.tool.as_str()) {
        return Err(format!(
            "only approvals of {} may be delegated, not `{}`",
            ALLOWED_TOOLS.join(", "),
            spec.tool
        ));
    }
    if !id_like(&spec.instance) {
        return Err("the grant must name one instance by its id".into());
    }
    if spec.grantee_id.trim().is_empty() {
        return Err("the grant must name the agent it is for".into());
    }
    let c = &spec.constraints;
    if c.connection.trim().is_empty() || c.connection.len() > 200 {
        return Err("the grant must name one connection".into());
    }
    if c.keys.is_empty() {
        return Err("the grant must name the exact keys; a prefix is never delegated".into());
    }
    if c.keys.len() > MAX_KEYS {
        return Err(format!("a grant names at most {MAX_KEYS} keys"));
    }
    if c.keys.iter().any(|k| k.is_empty() || k.len() > 1024) {
        return Err("each key must be 1 to 1024 bytes".into());
    }
    if c.keys.windows(2).any(|w| w[0] >= w[1]) {
        return Err("the keys must be sorted and distinct".into());
    }
    if c.max_live_bytes == 0 {
        return Err("max_live_bytes must be more than 0".into());
    }
    if !c.max_usd.is_finite() || c.max_usd <= 0.0 || c.max_usd > MAX_USD {
        return Err(format!("max_usd must be more than 0 and at most {MAX_USD}"));
    }
    if c.archive_inflated_gib == Some(0)
        || c.archive_member_gib == Some(0)
        || c.skip_over == Some(0)
        || c.scratch_gib == Some(0)
    {
        return Err(
            "archive limits, skip_over and scratch_gib must be more than 0 when set".into(),
        );
    }
    if c.max_minutes.is_some_and(|m| m == 0 || m > 24 * 60) {
        return Err("max_minutes must be 1 to 1440".into());
    }
    match c.reopen_kept_archives.as_deref() {
        None | Some("true") => {}
        Some("all") if !c.keep_archives => {}
        Some("all") => return Err("reopen_kept_archives \"all\" needs keep_archives false".into()),
        Some(other) => {
            return Err(format!(
                "reopen_kept_archives must be off, \"true\" or \"all\", not `{other}`"
            ));
        }
    }
    if spec.expires_ms <= now_ms {
        return Err("the grant's expiry has passed".into());
    }
    if spec.expires_ms > now_ms.saturating_add(MAX_TTL_MS) {
        return Err("a grant lasts at most 24 hours".into());
    }
    if spec.uses == 0 || spec.uses > MAX_USES {
        return Err(format!("a grant has 1 to {MAX_USES} uses"));
    }
    Ok(())
}

/// Why `caller_id` may not use grant `g` at `now_ms`, if it may not: it must be the grantee's,
/// not revoked, not expired and not used up.
pub fn usable(g: &Grant, caller_id: &str, now_ms: i64) -> Result<(), String> {
    if g.revoked_ms.is_some() {
        return Err(format!("grant {} was revoked", g.id));
    }
    if now_ms >= g.spec.expires_ms {
        return Err(format!("grant {} has expired", g.id));
    }
    if g.uses_left == 0 {
        return Err(format!("grant {} is used up", g.id));
    }
    if g.grantee_id != caller_id || g.spec.grantee_id != caller_id {
        return Err(format!("grant {} is for another agent", g.id));
    }
    Ok(())
}

/// Whether the planned run `f` is one grant constraints `c` on `instance` cover: closed world,
/// answering the first difference.
pub fn matches(c: &IngestConstraints, instance: &str, f: &IngestFacts) -> Result<(), String> {
    let differs = |what: &str| Err(format!("the plan's {what} is not the granted one"));
    if f.extras {
        return Err(
            "the plan sets options the grant does not cover (such as a prefix, a shard, \
             only_over or revalidate)"
                .into(),
        );
    }
    if f.adapter != ADAPTER {
        return differs("adapter");
    }
    if f.instance != instance {
        return differs("instance");
    }
    if f.connection != c.connection {
        return differs("connection");
    }
    let Some(keys) = &f.keys else {
        return Err("the plan lists a prefix, not the granted exact keys".into());
    };
    let keys = normalize_keys(keys);
    if keys != c.keys {
        return Err(format!(
            "the plan's keys are not the granted ones ({} keys, sha256 {}; granted {} keys)",
            keys.len(),
            &keys_digest(&keys)[..12],
            c.keys.len()
        ));
    }
    if f.dry_run != c.dry_run {
        return differs("dry_run");
    }
    if f.keep_archives != c.keep_archives {
        return differs("keep_archives");
    }
    if f.reopen_kept_archives != c.reopen_kept_archives {
        return differs("reopen_kept_archives");
    }
    if f.archive_inflated_gib != c.archive_inflated_gib {
        return differs("archive_inflated_gib");
    }
    if f.archive_member_gib != c.archive_member_gib {
        return differs("archive_member_gib");
    }
    if f.skip_over != c.skip_over {
        return differs("skip_over");
    }
    if f.scratch_gib != c.scratch_gib {
        return differs("scratch_gib");
    }
    if f.continuation && !c.allow_continuation {
        return Err("the plan continues an earlier run, which the grant does not cover".into());
    }
    match f.max_live_bytes {
        Some(b) if b > c.max_live_bytes => {
            return Err(format!(
                "the plan's live cap of {b} bytes is over the granted {}",
                c.max_live_bytes
            ));
        }
        None if !f.dry_run => {
            return Err("the plan has no live cap; the grant needs one".into());
        }
        _ => {}
    }
    if let Some(limit) = c.max_minutes {
        match f.max_minutes {
            Some(m) if m <= limit => {}
            Some(m) => {
                return Err(format!(
                    "the plan's {m} minutes are over the granted {limit}"
                ));
            }
            None => return Err("the plan has no time limit; the grant needs one".into()),
        }
    }
    if !f.usd_bound.is_finite() || f.usd_bound > c.max_usd {
        return Err(format!(
            "the plan's cost bound of ${:.2} is over the granted ${:.2}",
            f.usd_bound, c.max_usd
        ));
    }
    Ok(())
}

/// `ms` since the epoch as `YYYY-MM-DD HH:MM UTC`.
pub fn when(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let mins = ms.div_euclid(60_000).rem_euclid(24 * 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", mins / 60, mins % 60)
}

/// What the person reads before approving `spec`: every limit, one per line.
pub fn lines(spec: &Spec) -> Vec<String> {
    let c = &spec.constraints;
    let mut out = vec![
        format!(
            "Let the agent approve `{}` runs on instance {} (DigitalOcean), without you.",
            spec.tool, spec.instance
        ),
        format!("Only through connection {}.", c.connection),
        format!(
            "Only exactly these {} objects (sha256 {}); no prefix listing.",
            c.keys.len(),
            keys_digest(&c.keys)
        ),
        if c.dry_run {
            "Dry run only: read and report, write nothing.".to_string()
        } else {
            format!("Live run, writing at most {} bytes.", c.max_live_bytes)
        },
        if c.keep_archives {
            "Keep archive containers.".to_string()
        } else {
            "Do not keep archive containers.".to_string()
        },
    ];
    match c.reopen_kept_archives.as_deref() {
        Some("all") => out.push("Reopen all stored ZIPs (reopen_kept_archives \"all\").".into()),
        Some(_) => out.push("Reopen stored ZIPs not opened completely.".into()),
        None => out.push("Do not reopen stored ZIPs.".into()),
    }
    if let (Some(tree), Some(member)) = (c.archive_inflated_gib, c.archive_member_gib) {
        out.push(format!(
            "ZIP limits exactly {tree} GiB per archive tree and {member} GiB per member."
        ));
    } else if let Some(tree) = c.archive_inflated_gib {
        out.push(format!("ZIP limit exactly {tree} GiB per archive tree."));
    } else if let Some(member) = c.archive_member_gib {
        out.push(format!("ZIP limit exactly {member} GiB per member."));
    } else {
        out.push("Default ZIP limits.".into());
    }
    if let Some(b) = c.skip_over {
        out.push(format!("Skip objects over exactly {b} bytes."));
    }
    if let Some(g) = c.scratch_gib {
        out.push(format!("Exactly {g} GiB of scratch."));
    }
    out.push(format!(
        "Cost bound at most ${:.2} per run{}.",
        c.max_usd,
        c.max_minutes
            .map_or_else(String::new, |m| format!(", at most {m} minutes"))
    ));
    out.push(if c.allow_continuation {
        "Continuations of an earlier run are covered.".to_string()
    } else {
        "No continuation of an earlier run.".to_string()
    });
    out.push(format!(
        "At most {} approval(s), until {}. Revoke any time; anything else still waits for you.",
        spec.uses,
        when(spec.expires_ms)
    ));
    out
}
