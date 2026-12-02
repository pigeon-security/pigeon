//! Time-bound approval delegation (docs/plans/approval-delegation.md). This is the minimal
//! interface the ingest plan side reads into; the grant model itself lands beside it.

/// What a DigitalOcean `ingest_run` approval's payload commits to, read by
/// `pigeon_capabilities::ingest::delegation_facts` for a grant's closed-world match.
///
/// - `keys`: the exact key set, sorted and distinct; None for a prefix listing.
/// - `reopen_kept_archives`: None when off, `"true"` for incomplete ZIPs, `"all"` for all.
/// - `max_live_bytes`: the live cap of a live run; None for a dry run or an older plan.
/// - `usd_bound`: Droplet and volume cost if the run lasts until `max_minutes`.
/// - `extras`: the plan uses something outside the delegable shape (a prefix listing, a
///   pick-up of only some keys or only large objects, a shard, revalidate, transform links,
///   skipped large objects, non-default archive limits, fingerprints, a non-default size or
///   local scratch, no named connection or no managed destination grant).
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
}
