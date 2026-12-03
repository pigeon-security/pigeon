//! The console's timeline (docs/plans/console-timeline.md): `timeline_list`, one newest-first,
//! paged list of everything pigeon did for the person across Sites, Data, Platform and
//! Approvals, threads folded; and `timeline_summary`, the activity and cost a range shows. Both
//! are read-only, ask membership themselves ([`crate::membership::OWN_TOOLS`]) and are served
//! by the console capability.
//!
//! Each source is read through its own tool, as the person, within [`SOURCE_MS`]; one that
//! fails or is slow is named in `unavailable` and the rest still answers. The adapters (one per
//! source), the folding of threads (T3), the filters, the paging and the summary are pure and
//! tested by the smoke suite; only [`call`] reads anything.

use std::collections::{BTreeMap, BTreeSet};

use pigeon_core::mcp::Tool;
use serde::Serialize;
use serde_json::{Map, Value, json};
use worker::{Error, Result};

use crate::Context;
use crate::membership::{Access, Role};
use crate::row_text::{
    approval_failure, clip_line, detail_line, first_line, line, provider_failure,
};

/// The list's tool name.
pub const LIST: &str = "timeline_list";
/// The summary's tool name.
pub const SUMMARY: &str = "timeline_summary";

/// The groups a row belongs to (T2).
pub const GROUPS: &[&str] = &["sites", "data", "platform", "appr"];
/// The ranges the summary takes (T5).
pub const RANGES: &[&str] = &["1d", "7d", "31d", "all"];
/// The groups cost is shown by (T9).
pub const COST_GROUPS: &[&str] = &["sites", "data", "platform"];

/// Rows per page when `limit` is absent, and the most a page holds.
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 100;
/// How long one source may take, in milliseconds, so every source together stays inside the
/// console's 10-second read limit (`console::READ_MS`).
pub const SOURCE_MS: u64 = 5_000;
/// How long the ingest plans of a page may take to read, after the sources.
pub const PLAN_MS: u64 = 2_500;
/// The most spaces one per-space source (`jobs_list`, `site_releases`) reads at once.
pub const MAX_SPACES: usize = 12;
/// The most finished ingest threads of one page whose follow-up plans are read.
pub const MAX_PLANS: usize = 6;

const DAY_MS: i64 = 86_400_000;

/// The two tools, as the console capability registers them.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: LIST,
            description: "The person's timeline, newest first: site releases, ingest runs, \
                          landings with their CI jobs, agent runs and decided approvals, each \
                          thread folded into one row, with what waits for them pinned when no \
                          cursor is given. Every space they are a member of, or one. Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "instance": { "type": "string", "description": "One space's id; every space the person is a member of when absent." },
                    "from_ms": { "type": "integer", "description": "The range's start, in ms since the epoch." },
                    "to_ms": { "type": "integer", "description": "The range's end, in ms since the epoch." },
                    "groups": {
                        "type": "array",
                        "items": { "type": "string", "enum": GROUPS },
                        "description": "Only these groups; every group when absent."
                    },
                    "q": { "type": "string", "description": "Only rows whose text contains this." },
                    "cursor": { "type": "string", "description": "The previous page's `cursor`." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Rows per page; 50 when absent." }
                },
                "required": ["from_ms", "to_ms"]
            }),
        },
        Tool {
            name: SUMMARY,
            description: "The timeline's summary over a range: per group, its count and the \
                          spans and events the activity chart draws; daily cost by Sites, Data \
                          and Platform. Every space the person is a member of, or one. \
                          Read-only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "instance": { "type": "string", "description": "One space's id; every space the person is a member of when absent." },
                    "range": { "type": "string", "enum": RANGES, "description": "The range, ending now." }
                },
                "required": ["range"]
            }),
        },
    ]
}

// ---- Rows ----

/// One row of the timeline: a thread, with what it folded in `children` (oldest first).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    pub group: &'static str,
    pub kind: &'static str,
    pub instance: String,
    pub title: String,
    pub subtitle: Option<String>,
    /// The source's state, verbatim.
    pub state: String,
    pub tone: &'static str,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    /// The newest time in the thread: the sort key, descending.
    pub at_ms: i64,
    pub usd: Option<f64>,
    pub by: Option<String>,
    pub facts: Vec<(String, String)>,
    pub children: Vec<Row>,
    pub approved_by: Option<Box<Row>>,
    pub actions: Vec<RowAction>,
    pub links: BTreeMap<&'static str, String>,
    /// An approval card's row: the card itself, which carries its own steps (check, approve,
    /// discard) in place of the generic approve and deny.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<crate::cards::View>,
    /// A fixed Activity key for failed approval execution.
    #[serde(skip)]
    approval_failure: Option<&'static str>,
    /// The source's own id, such as a run's or a landing's.
    #[serde(skip)]
    pub source: String,
    /// Whether it is still going: live work is pinned, not placed on the spine (T4).
    #[serde(skip)]
    pub live: bool,
}

/// What a person can do from a row, through the console's write path (`console::write`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RowAction {
    pub action: &'static str,
    pub target: Value,
    pub change: Value,
    pub label: &'static str,
}

impl Row {
    fn new(
        group: &'static str,
        kind: &'static str,
        source: &str,
        instance: &str,
        title: String,
        state: &str,
        started_ms: i64,
    ) -> Row {
        Row {
            id: format!("{kind}:{source}"),
            group,
            kind,
            instance: instance.to_string(),
            title,
            subtitle: None,
            state: state.to_string(),
            tone: tone(state),
            started_ms,
            ended_ms: None,
            at_ms: started_ms,
            usd: None,
            by: None,
            facts: Vec::new(),
            children: Vec::new(),
            approved_by: None,
            actions: Vec::new(),
            links: BTreeMap::new(),
            card: None,
            approval_failure: None,
            source: source.to_string(),
            live: false,
        }
    }

    fn fact(&mut self, label: &str, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() {
            self.facts.push((label.to_string(), value));
        }
    }

    /// Sets `at_ms` to the newest time in the thread, and orders the children oldest first.
    fn settle(&mut self) {
        self.subtitle = self
            .subtitle
            .as_deref()
            .and_then(line)
            .and_then(|s| clip_line(s, 160));
        self.children
            .sort_by(|a, b| (a.started_ms, &a.id).cmp(&(b.started_ms, &b.id)));
        let mut at = self.started_ms.max(self.ended_ms.unwrap_or(i64::MIN));
        at = at.max(self.at_ms);
        for c in &self.children {
            at = at.max(c.at_ms);
        }
        self.at_ms = at;
    }

    /// The end of the thread's span: none while it is live.
    fn end(&self) -> Option<i64> {
        (!self.live).then_some(self.at_ms.max(self.ended_ms.unwrap_or(i64::MIN)))
    }

    /// Whether the thread's span meets `[from, to]`.
    pub fn overlaps(&self, from: i64, to: i64) -> bool {
        self.started_ms.min(self.at_ms) <= to && self.end().is_none_or(|end| end >= from)
    }

    /// Whether `q` (lowercase) is in its title, subtitle or facts.
    pub fn matches(&self, q: &str) -> bool {
        let has = |s: &str| s.to_lowercase().contains(q);
        has(&self.title)
            || self.subtitle.as_deref().is_some_and(has)
            || self.facts.iter().any(|(l, v)| has(l) || has(v))
            || (self.kind == "approval" && self.children.iter().any(|r| r.matches(q)))
            || self.approved_by.as_ref().is_some_and(|r| r.matches(q))
    }
}

/// A state's tone: `ok`, `bad`, `warn` (waits for someone), `run` (going) or `stop`.
pub fn tone(state: &str) -> &'static str {
    match state {
        "done" | "succeeded" | "landed" | "passed" | "live" | "approved" | "used" | "finished" => {
            "ok"
        }
        "failed" | "error" | "test_failed" | "refused" | "deploy_failed" | "merge_refused"
        | "rebase_refused" | "gone" | "timed_out" | "over_budget" => "bad",
        "pending" | "awaiting_approval" | "waiting" => "warn",
        "queued" | "dispatched" | "starting" | "running" | "preparing" | "cleaning_up"
        | "checking" | "testing" | "ready" | "merging" | "merged" | "deploying" => "run",
        _ => "stop",
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// `n` with thousands separators, such as `48,310`.
pub fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `n` bytes in words, such as `62.4 GB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut x = n as f64;
    let mut unit = 0;
    while x >= 1000.0 && unit < UNITS.len() - 1 {
        x /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{x:.1} {}", UNITS[unit])
    }
}

/// A duration in words, such as `9 min` or `2 h 5 min`.
pub fn took(ms: i64) -> String {
    let min = (ms.max(0) + 30_000) / 60_000;
    match min {
        0 => "under a minute".into(),
        m if m < 60 => format!("{m} min"),
        m if m % 60 == 0 => format!("{} h", m / 60),
        m => format!("{} h {} min", m / 60, m % 60),
    }
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.as_array()
        .or_else(|| v[key].as_array())
        .map_or(&[], Vec::as_slice)
}

// ---- Data: ingest runs (`jobs_list`) ----

/// The ingest runs of `instance` in a `jobs_list` answer as threads: a continuation or pick-up
/// folded into the run it continues, through a chain of them, oldest first. Runner checks and
/// shard runs are left out (shards are already folded by `jobs_list`).
pub fn ingest_rows(instance: &str, answer: &Value) -> Vec<Row> {
    let jobs: Vec<&Value> = list(answer, "jobs")
        .iter()
        .filter(|j| j["kind"] != "runner_check" && j["parent"].is_null())
        .filter(|j| j["id"].is_string())
        .collect();
    let by_id: BTreeMap<&str, &Value> = jobs
        .iter()
        .filter_map(|j| Some((j["id"].as_str()?, *j)))
        .collect();
    // The run a job's chain starts at: follow `continues` while it names a listed run.
    let root_of = |id: &str| -> String {
        let mut at = id;
        for _ in 0..by_id.len() {
            match by_id
                .get(at)
                .and_then(|j| j["continues"].as_str())
                .filter(|c| by_id.contains_key(c) && *c != at)
            {
                Some(next) => at = next,
                None => break,
            }
        }
        at.to_string()
    };
    let mut roots: BTreeMap<String, Row> = BTreeMap::new();
    let mut children: Vec<(String, Row)> = Vec::new();
    for job in &jobs {
        let id = job["id"].as_str().unwrap_or_default();
        let row = ingest_row(instance, job);
        let root = root_of(id);
        if root == id {
            roots.insert(root, row);
        } else {
            children.push((root, row));
        }
    }
    for (root, child) in children {
        if let Some(r) = roots.get_mut(&root) {
            r.live |= child.live;
            r.children.push(child);
        }
    }
    roots
        .into_values()
        .map(|mut r| {
            r.settle();
            r
        })
        .collect()
}

fn ingest_row(instance: &str, job: &Value) -> Row {
    let id = job["id"].as_str().unwrap_or_default();
    let subject = text(&job["subject"]).unwrap_or_else(|| "—".into());
    let kind = job["kind"].as_str().unwrap_or("copy");
    let title = match kind {
        "dry_run" => format!("Dry run of {subject}"),
        "continuation" => "Ingest continuation".to_string(),
        "too_large_pickup" => "Large-file pick-up".to_string(),
        "failed_pickup" => "Failed-file pick-up".to_string(),
        _ => format!("Ingest {subject}"),
    };
    let state = job["state"].as_str().unwrap_or("queued");
    let mut row = Row::new(
        "data",
        "ingest",
        id,
        instance,
        title,
        state,
        job["started_ms"].as_i64().unwrap_or(0),
    );
    row.subtitle = Some(match job["continues"].as_str() {
        Some(c) => format!("Follows {c} · {subject}"),
        None => subject,
    });
    row.ended_ms = job["ended_ms"].as_i64();
    row.usd = job["estimated_usd"].as_f64();
    row.live = matches!(state, "queued" | "running" | "cleaning_up");
    if let Some(label) = text(&job["label"]).filter(|l| !l.eq_ignore_ascii_case(state)) {
        row.fact("State", label);
    }
    let p = &job["progress"];
    if p.is_object() {
        let done = p["files_done"].as_u64().unwrap_or(0);
        let listed = p["files_listed"].as_u64().unwrap_or(0);
        row.fact("Files", format!("{} of {}", count(done), count(listed)));
        row.fact("Bytes", bytes(p["bytes_done"].as_u64().unwrap_or(0)));
    }
    let provider = job["provider"].as_str().unwrap_or_default();
    let machine = job["machine"].as_str().unwrap_or_default();
    let compute = match job["region"].as_str() {
        Some(r) => format!("{provider} {machine} ({r})"),
        None => format!("{provider} {machine}"),
    };
    row.fact("Compute", compute.trim());
    if let Some(o) = detail_line(&job["outcome"], 160) {
        row.fact("Outcome", o);
    }
    if let Some(rev) = job["revision"].as_str() {
        row.fact("Runner", short(rev));
    }
    row.links.insert("run", id.to_string());
    row.settle();
    row
}

/// The follow-up plans a finished ingest run's `jobs_get` detail offers (its `actions`), as the
/// console's `data-ingest-plan` write takes them: a continuation, and pick-ups of the files it
/// skipped as too large or that failed. Pure.
pub fn ingest_plan_actions(instance: &str, run: &str, detail: &Value) -> Vec<RowAction> {
    let a = &detail["actions"];
    let Some(connection) = a["connection"].as_str() else {
        return Vec::new();
    };
    let plan = |only: Option<&str>| {
        let mut change = json!({ "continue": run, "connection": connection });
        if let Some(only) = only {
            change["only"] = json!(only);
        }
        if let Some(size) = a["size_bytes"].as_u64().filter(|n| *n > 0) {
            change["size_bytes"] = json!(size);
            change["max_live_bytes"] = json!(size);
        }
        change
    };
    let mut out = Vec::new();
    let act = |change, label| RowAction {
        action: "data-ingest-plan",
        target: json!(instance),
        change,
        label,
    };
    if a["continue"] == true {
        out.push(act(plan(None), "Plan a continuation"));
    }
    if a["too_large"].as_u64().is_some_and(|n| n > 0) {
        out.push(act(plan(Some("too_large")), "Plan a large-file pick-up"));
    }
    if a["failed"].as_u64().is_some_and(|n| n > 0) {
        out.push(act(plan(Some("failed")), "Plan a failed-file pick-up"));
    }
    out
}

/// The run a finished ingest thread's plans follow: its newest run.
pub fn newest_run(row: &Row) -> &str {
    row.children
        .iter()
        .max_by_key(|c| (c.started_ms, c.id.clone()))
        .map_or(row.source.as_str(), |c| c.source.as_str())
}

// ---- Platform: landings with their CI jobs (`land_list`, `ci_jobs`) ----

/// The landing a CI job is for: its `landing` field, else a task `land <id> …`.
pub fn ci_landing(job: &Value) -> Option<String> {
    text(&job["landing"]).or_else(|| {
        let task = job["task"].as_str()?.trim();
        let rest = task.strip_prefix("land ")?;
        rest.split_whitespace().next().map(str::to_string)
    })
}

/// The landings of a `land_list` answer, each with the CI jobs of a `ci_jobs` answer that are
/// for it folded in. Landings belong to the home space `home`.
pub fn landing_rows(home: &str, landings: &Value, ci: &Value) -> Vec<Row> {
    let mut jobs: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for j in list(ci, "jobs") {
        if let Some(l) = ci_landing(j) {
            jobs.entry(l).or_default().push(j);
        }
    }
    list(landings, "landings")
        .iter()
        .filter_map(|l| {
            let id = l["id"].as_str()?;
            Some(landing_row(
                home,
                l,
                jobs.get(id).map_or(&[], Vec::as_slice),
            ))
        })
        .collect()
}

fn landing_state(state: &str) -> Option<crate::land::state::State> {
    crate::land::state::State::named(state)
}

fn landing_row(home: &str, l: &Value, jobs: &[&Value]) -> Row {
    let id = l["id"].as_str().unwrap_or_default();
    let branch = l["branch"].as_str().unwrap_or_default();
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let state = l["state"].as_str().unwrap_or("checking");
    let children: Vec<Row> = jobs.iter().map(|j| ci_row(home, j)).collect();
    let updated = l["updated_at"].as_i64().unwrap_or(0);
    let started = l["created_at"]
        .as_i64()
        .or_else(|| children.iter().map(|c| c.started_ms).min())
        .unwrap_or(updated);
    let mut row = Row::new(
        "platform",
        "landing",
        id,
        home,
        format!("Land {branch}"),
        state,
        started,
    );
    let st = landing_state(state);
    row.live = st.is_some_and(|s| !s.terminal());
    row.ended_ms = l["finished_at"]
        .as_i64()
        .or_else(|| st.filter(|s| s.terminal()).map(|_| updated));
    row.at_ms = updated.max(started);
    // land_list already redacted and clipped this detail before returning its compact row.
    row.subtitle = text(&l["detail"]);
    row.by = text(&l["by"]);
    if let Some(commit) = l["commit"].as_str() {
        row.fact("Commit", short(commit));
        row.links.insert("commit", short(commit));
    }
    if let Some(w) = l["workers"].as_array().filter(|w| !w.is_empty()) {
        let names: Vec<&str> = w.iter().filter_map(Value::as_str).collect();
        row.fact("Workers", names.join(", "));
    }
    if l["incident"] == true {
        row.fact("Incident", "yes");
    }
    if let Some(job) = l["test_job"].as_str()
        && let Some(t) = children.iter().find(|c| c.source == job)
    {
        row.fact("Tests", t.state.clone());
    }
    let usd: f64 = children.iter().filter_map(|c| c.usd).sum();
    row.usd = (usd > 0.0).then_some(usd);
    row.children = children;
    row.links.insert("landing", id.to_string());
    row.settle();
    row
}

fn ci_row(home: &str, j: &Value) -> Row {
    let id = j["id"].as_str().unwrap_or_default();
    let created = j["created_at"].as_i64().unwrap_or(0);
    let started = j["started_at"].as_i64().unwrap_or(created);
    let state = j["state"].as_str().unwrap_or("queued");
    let name = text(&j["job"]).unwrap_or_else(|| "CI job".into());
    let mut row = Row::new("platform", "ci_job", id, home, name, state, started);
    row.subtitle = text(&j["task"]);
    row.ended_ms = j["finished_at"].as_i64();
    row.live = matches!(state, "queued" | "dispatched" | "running");
    if let Some(ms) = j["duration_ms"].as_i64() {
        row.fact("Took", took(ms));
    }
    if let Some(n) = j["attempt"].as_i64().filter(|n| *n > 1) {
        row.fact("Attempt", n.to_string());
    }
    if let Some(d) = detail_line(&j["detail"], 160) {
        row.fact("Detail", d);
    }
    if let Some(c) = j["commit"].as_str() {
        row.links.insert("commit", short(c));
    }
    row.settle();
    row
}

// ---- Platform: agent runs (`ai_agents_status`) ----

/// A money string such as `$0.25` as dollars.
fn dollars(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim_start_matches('$').parse().ok())
}

/// The runs of an `ai_agents_status` listing, executors folded into the planner they ran for
/// (through `parent_run`, to the top). Runs belong to the home space `home`.
pub fn agent_rows(home: &str, status: &Value) -> Vec<Row> {
    let runs: Vec<&Value> = list(status, "runs")
        .iter()
        .filter(|r| r["run"].is_string())
        .collect();
    let by_id: BTreeMap<&str, &Value> = runs
        .iter()
        .filter_map(|r| Some((r["run"].as_str()?, *r)))
        .collect();
    let top_of = |id: &str| -> String {
        let mut at = id;
        for _ in 0..by_id.len() {
            match by_id
                .get(at)
                .and_then(|r| r["parent_run"].as_str())
                .filter(|p| by_id.contains_key(p) && *p != at)
            {
                Some(next) => at = next,
                None => break,
            }
        }
        at.to_string()
    };
    let mut tops: BTreeMap<String, Row> = BTreeMap::new();
    let mut children: Vec<(String, Row)> = Vec::new();
    for r in &runs {
        let id = r["run"].as_str().unwrap_or_default();
        let row = agent_row(home, r);
        let top = top_of(id);
        if top == id {
            tops.insert(top, row);
        } else {
            children.push((top, row));
        }
    }
    for (top, child) in children {
        if let Some(t) = tops.get_mut(&top) {
            t.children.push(child);
        }
    }
    tops.into_values()
        .map(|mut t| {
            t.settle();
            t
        })
        .collect()
}

fn agent_row(home: &str, r: &Value) -> Row {
    let id = r["run"].as_str().unwrap_or_default();
    let created = r["created_at"].as_i64().unwrap_or(0);
    let state = r["state"].as_str().unwrap_or("queued");
    let title = text(&r["name"])
        .or_else(|| text(&r["title"]))
        .or_else(|| first_line(&r["brief"], 80))
        .unwrap_or_else(|| format!("Run {id}"));
    let mut row = Row::new(
        "platform",
        "agent_run",
        id,
        home,
        title,
        state,
        r["started_at"].as_i64().unwrap_or(created),
    );
    row.ended_ms = r["ended_at"].as_i64();
    row.live = row.ended_ms.is_none();
    row.subtitle = detail_line(&r["step"], 120);
    let spent = &r["spent"];
    row.usd = dollars(&spent["total_cost"]).or_else(|| spent["cost_usd"].as_f64());
    if let Some(role) = text(&r["role"]) {
        row.fact("Role", role);
    }
    if let Some(turns) = spent["turns"].as_u64() {
        row.fact("Turns", turns.to_string());
    }
    if let Some(m) = text(&r["model"]) {
        row.fact("Model", m);
    }
    if let Some(b) = text(&r["branch"]) {
        row.fact("Branch", b);
    }
    row.links.insert("run", id.to_string());
    row.settle();
    row
}

// ---- Approvals (`approvals_list`, `approvals::decided_for`) ----

/// Whether an `approvals_list` draft proposes a new space: its record starts from version 0.
pub fn new_space(draft: &Value) -> bool {
    draft["summary"]["version_from"].as_u64() == Some(0)
}

/// The approvals waiting in an `approvals_list` answer, each about its instance (`home` when it
/// names none). They go to `pinned`.
pub fn pending_rows(listing: &Value, home: &str) -> Vec<Row> {
    let mut out = Vec::new();
    let mut push = |item: &Value, instance: Option<&str>, subtitle: Option<String>| {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        let created = item["created_ms"].as_i64().unwrap_or(0);
        let title = text(&item["plain"]).unwrap_or_else(|| format!("Approve {id}"));
        let mut row = Row::new(
            "appr",
            "approval",
            id,
            instance.unwrap_or(home),
            title,
            "pending",
            created,
        );
        row.subtitle = subtitle;
        row.live = true;
        // A grant names no caller: it is asked by its grantee.
        row.by = text(&item["caller"])
            .or_else(|| text(&item["caller"]["name"]))
            .or_else(|| text(&item["grantee"]));
        if let Some(e) = item["expires_ms"].as_i64() {
            row.fact("Expires", e.to_string());
        }
        if let Some(d) = text(&item["digest"]) {
            row.fact("Digest", d);
        }
        row.links.insert("approval", id.to_string());
        row.settle();
        out.push(row);
    };
    for c in list(listing, "calls") {
        push(c, c["args"]["instance"].as_str(), text(&c["tool"]));
    }
    for d in list(listing, "drafts") {
        // A new space's first record (from version 0) is about a space that does not exist
        // yet, so no space's view would hold it: it waits on the home space instead.
        if new_space(d) {
            let name = d["instance"].as_str().unwrap_or("?");
            push(d, None, Some(format!("New space {name}")));
        } else {
            push(d, d["instance"].as_str(), Some("Instance draft".into()));
        }
    }
    for p in list(listing, "plans") {
        push(p, p["instance"].as_str(), Some("Linked plan".into()));
    }
    for o in list(listing, "other") {
        push(
            o,
            o["summary"]["instance"].as_str(),
            text(&o["kind"]).map(|k| k.replace('_', " ")),
        );
    }
    // A delegation to grant (docs/plans/approval-delegation.md) waits for the passkey like the
    // rest: `approvals_list` keeps it out of `other`, so it is pinned from `grants`, asked by
    // its grantee.
    for g in list(listing, "grants") {
        push(g, g["instance"].as_str(), Some("Delegation".into()));
    }
    out
}

/// A card state's tone: waiting for the person (`warn`), refused (`bad`), being made (`run`),
/// made (`ok`) or ended unmade (`stop`).
pub fn card_tone(state: crate::cards::State) -> &'static str {
    use crate::cards::State;
    match state {
        State::Draft | State::Waiting | State::Ready => "warn",
        State::Failed | State::Broken => "bad",
        State::Applying => "run",
        State::Done => "ok",
        State::Denied | State::Expired => "stop",
    }
}

/// The open approval cards among `views` as rows: each pinned, with its card on the row
/// (docs/plans/console-approvals-home.md). Ended cards are left to the decided approvals.
pub fn card_rows(views: &[crate::cards::View]) -> Vec<Row> {
    use crate::cards::State;
    views
        .iter()
        .filter(|v| {
            !matches!(
                v.state,
                State::Done | State::Broken | State::Denied | State::Expired
            )
        })
        .map(|v| {
            let state = crate::to_value(v.state);
            let mut row = Row::new(
                "appr",
                "card",
                &v.id,
                &v.space,
                v.title.clone(),
                state.as_str().unwrap_or("draft"),
                v.created_ms,
            );
            row.tone = card_tone(v.state);
            row.subtitle = Some(v.label.clone());
            row.by = Some(v.asked.by.clone());
            row.live = true;
            row.fact("Expires", v.expires_ms.to_string());
            row.links.insert("card", v.id.clone());
            let mut card = v.clone();
            for key in ["error", "summary"] {
                if let Some(reason) = card.outcome[key]
                    .as_str()
                    .and_then(line)
                    .and_then(provider_failure)
                {
                    card.outcome[key] = json!(format!("Provider request failed ({reason})."));
                }
            }
            row.card = Some(card);
            row.settle();
            row
        })
        .collect()
}

/// The `recent` items of an `approvals_list` answer (what ran on approval in the last day) in
/// the shape of `approvals::decided_for`, for while that is not there. Older items omit state.
pub fn decided_from_recent(listing: &Value) -> Vec<Value> {
    list(listing, "recent")
        .iter()
        .map(|r| {
            json!({
                "id": r["id"], "kind": r["kind"], "subject": r["subject"],
                "instance": r["instance"], "state": r["state"].as_str().unwrap_or("used"), "tool": r["tool"],
                "title": r["title"], "status": r["status"], "summary": r["summary"], "error": r["error"],
                "decided_ms": r["decided_ms"].as_i64().or_else(|| r["started_ms"].as_i64()),
                "run": r["run"], "next": r["next"],
            })
        })
        .collect()
}

/// Decided approvals (as `approvals::decided_for` answers them) as rows, each with the run it
/// started, if any.
pub fn decided_rows(decided: &[Value], home: &str) -> Vec<(Option<String>, Row)> {
    decided
        .iter()
        .filter_map(|d| {
            let id = d["id"].as_str()?;
            let decision = d["state"].as_str().unwrap_or("used");
            let outcome = text(&d["status"]);
            // Subjects may be run IDs. Keep identifiers in links and attachment keys, not copy.
            let subject = d["subject"].as_str().filter(|_| d["kind"] == "ingest_run");
            let ids = [Some(id), d["run"].as_str(), subject];
            let safe = |s: &str| {
                !ids.iter()
                    .flatten()
                    .any(|id| !id.is_empty() && s.contains(id))
            };
            let display = |key, limit| {
                let v: &Value = &d[key];
                v.as_str().and_then(line).filter(|s| safe(s))?;
                detail_line(v, limit)
            };
            let title = display("title", 120);
            let verb = match decision {
                "approved" | "used" => "Approved",
                "denied" => "Denied",
                "expired" => "Expired",
                _ => "Decided",
            };
            let at = d["decided_ms"].as_i64().unwrap_or(0);
            let mut row = Row::new(
                "appr",
                "approval",
                id,
                d["instance"].as_str().unwrap_or(home),
                title.clone().unwrap_or_else(|| format!("{verb} request")),
                decision,
                at,
            );
            row.ended_ms = Some(at);
            row.subtitle = if outcome.as_deref() == Some("failed") {
                let (subtitle, key) = approval_failure(&d["error"]);
                row.approval_failure = Some(key);
                Some(subtitle)
            } else {
                display("summary", 160).filter(|s| title.as_ref() != Some(s))
            };
            if let Some(t) = text(&d["tool"]).filter(|s| safe(s)) {
                row.fact("Tool", t);
            }
            if let Some(status) = outcome {
                row.tone = tone(&status);
                row.fact("Outcome", status);
            }
            row.links.insert("approval", id.to_string());
            // Approved by an agent under a delegation grant, not by the person
            // (docs/plans/approval-delegation.md).
            if let Some(grant) = d["delegated_by_grant"].as_str() {
                row.links.insert("grant", grant.to_string());
                row.by = text(&d["decided_by"]);
            }
            row.settle();
            Some((text(&d["run"]), row))
        })
        .collect()
}

/// Folds visible decided approvals into threads and attaches them to any run they started.
/// `next` maps approval IDs to their successors. Pending successors stay pinned and actionable.
pub fn attach(
    rows: &mut Vec<Row>,
    mut decided: Vec<(Option<String>, Row)>,
    next: &BTreeMap<&str, &str>,
) {
    let ids: BTreeMap<_, _> = decided
        .iter()
        .enumerate()
        .map(|(i, (_, r))| (r.source.as_str(), i))
        .collect();
    let pending: BTreeSet<_> = rows
        .iter()
        .filter(|r| r.live && matches!(r.kind, "approval" | "card"))
        .map(|r| r.source.as_str())
        .collect();
    let mut parent = vec![None; decided.len()];
    let mut pending_next = vec![None; decided.len()];
    for (&from, &to) in next {
        if let Some(&i) = ids.get(from) {
            if let Some(&j) = ids.get(to) {
                // When two records name the same successor, keep one edge, deterministically.
                if i != j && parent[j].is_none() {
                    parent[j] = Some(i);
                }
            } else if pending.contains(to) {
                pending_next[i] = Some(to);
            }
        }
    }
    // Walk backward to the first available hop. In a cycle, use the smallest approval ID
    // in the cycle as the root, regardless of which row we started from.
    let root = |i| {
        let mut path = Vec::new();
        let mut seen = BTreeMap::new();
        let mut at = i;
        loop {
            if let Some(repeated) = seen.insert(at, path.len()) {
                return path[repeated..]
                    .iter()
                    .copied()
                    .min_by_key(|&p: &usize| decided[p].1.source.as_str())
                    .unwrap_or(i);
            }
            path.push(at);
            match parent[at] {
                Some(p) => at = p,
                None => return at,
            }
        }
    };
    let mut threads: Vec<Vec<usize>> = vec![Vec::new(); decided.len()];
    for i in 0..decided.len() {
        threads[root(i)].push(i);
    }

    // Reserve the same attachment slots as before folding (including matches to run children).
    let mut claimed = BTreeSet::new();
    let targets: Vec<_> = decided
        .iter()
        .map(|(run, _)| {
            let run = run.as_deref()?;
            let i = rows.iter().enumerate().position(|(i, r)| {
                matches!(r.kind, "ingest" | "agent_run")
                    && r.approved_by.is_none()
                    && !claimed.contains(&i)
                    && (r.source == run || r.children.iter().any(|c| c.source == run))
            })?;
            claimed.insert(i);
            Some(i)
        })
        .collect();
    for ((_, row), next) in decided.iter_mut().zip(pending_next) {
        if let Some(id) = next {
            row.links.insert("next", id.to_string());
        }
    }
    for (i, steps) in threads
        .into_iter()
        .enumerate()
        .filter(|(_, s)| !s.is_empty())
    {
        let mut thread = decided[i].1.clone();
        thread.children.extend(
            steps
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| decided[j].1.clone()),
        );
        thread.settle();
        let mut attachments = steps.into_iter().filter_map(|j| Some((j, targets[j]?)));
        if let Some((starter, target)) = attachments.next() {
            if starter != i {
                rows[target]
                    .links
                    .insert("started_by", decided[starter].1.source.clone());
            }
            rows[target].approved_by = Some(Box::new(thread));
            // If different steps started different runs, preserve those runs' own attribution
            // without repeating the entire thread or adding a standalone duplicate.
            for (j, target) in attachments {
                rows[target].approved_by = Some(Box::new(decided[j].1.clone()));
            }
        } else {
            rows.push(thread);
        }
    }
}

// ---- Sites: releases (`site_releases`) ----

/// The releases of a `site_releases` answer that say when they were published (`published_at`;
/// older releases do not, and are left out).
pub fn release_rows(instance: &str, answer: &Value) -> Vec<Row> {
    let site = text(&answer["site"]).unwrap_or_else(|| instance.to_string());
    list(answer, "releases")
        .iter()
        .filter_map(|r| {
            let id = r["release"].as_str()?;
            let at = r["published_at"].as_i64()?;
            let state = if r["live"] == true {
                "live"
            } else {
                "superseded"
            };
            let mut row = Row::new(
                "sites",
                "release",
                id,
                instance,
                format!("Published {site}"),
                state,
                at,
            );
            row.ended_ms = Some(at);
            row.by = text(&r["published_by"]);
            row.subtitle = r["base_url"].as_str().map(|u| {
                let host = u.split("://").nth(1).unwrap_or(u);
                host.trim_end_matches('/').to_string()
            });
            if let Some(c) = r["commit"].as_str() {
                row.fact("Commit", short(c));
                row.links.insert("commit", short(c));
            }
            if let Some(t) = text(&r["template"]) {
                let v = text(&r["template_version"]).map_or(String::new(), |v| format!(" {v}"));
                row.fact("Template", format!("{t}{v}"));
            }
            row.links.insert("release", id.to_string());
            row.settle();
            Some(row)
        })
        .collect()
}

// ---- Actions ----

fn operator(access: &Access, instance: &str) -> bool {
    access.role(instance).is_some_and(|r| r >= Role::Operator)
}

/// Adds the actions the person may take on `row` (with `home` the home space's id): approve or
/// deny a pending approval, stop a live agent run, cancel a landing that has not touched main,
/// roll a site back to a release that is not live. Each needs operator where the write is
/// checked (`membership::write_need`). The ingest plans come from [`ingest_plan_actions`].
pub fn add_actions(row: &mut Row, access: &Access, home: Option<&str>) {
    let on_home = home.is_some_and(|h| operator(access, h));
    let id = json!(row.source);
    match row.kind {
        "approval" if row.state == "pending" && operator(access, &row.instance) => {
            row.actions.push(RowAction {
                action: "approval-approve",
                target: id.clone(),
                change: Value::Null,
                label: "Approve with passkey",
            });
            row.actions.push(RowAction {
                action: "approval-deny",
                target: id,
                change: Value::Null,
                label: "Deny",
            });
        }
        "agent_run" if row.live && on_home => row.actions.push(RowAction {
            action: "run-stop",
            target: id,
            change: json!({}),
            label: "Stop run",
        }),
        "landing" if on_home && landing_state(&row.state).is_some_and(|s| s.cancellable()) => {
            row.actions.push(RowAction {
                action: "land-cancel",
                target: id,
                change: json!({}),
                label: "Cancel landing",
            });
        }
        "release" if row.state != "live" && operator(access, &row.instance) => {
            row.actions.push(RowAction {
                action: "site-rollback",
                target: json!(row.instance),
                change: json!({ "release": row.source }),
                label: "Roll back to this release",
            });
        }
        _ => {}
    }
}

// ---- Query, filters and paging ----

/// `timeline_list`'s arguments, checked.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub from_ms: i64,
    pub to_ms: i64,
    /// The groups asked for; every group when `None`.
    pub groups: Option<BTreeSet<&'static str>>,
    /// Lowercase.
    pub q: Option<String>,
    pub cursor: Option<(i64, String)>,
    pub limit: usize,
}

impl Query {
    pub fn parse(args: &Value) -> std::result::Result<Query, String> {
        let from_ms = args["from_ms"]
            .as_i64()
            .ok_or("`from_ms` is a time in ms")?;
        let to_ms = args["to_ms"].as_i64().ok_or("`to_ms` is a time in ms")?;
        if from_ms > to_ms {
            return Err("`from_ms` is after `to_ms`".into());
        }
        let groups = match &args["groups"] {
            Value::Null => None,
            Value::Array(a) => Some(
                a.iter()
                    .map(|g| {
                        g.as_str()
                            .and_then(|g| GROUPS.iter().find(|k| **k == g).copied())
                            .ok_or_else(|| format!("`groups` holds {}", GROUPS.join(", ")))
                    })
                    .collect::<std::result::Result<BTreeSet<_>, _>>()?,
            ),
            _ => return Err("`groups` is a list".into()),
        };
        let q = match &args["q"] {
            Value::Null => None,
            Value::String(s) => Some(s.trim().to_lowercase()).filter(|s| !s.is_empty()),
            _ => return Err("`q` is text".into()),
        };
        let cursor = match &args["cursor"] {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::String(s) => Some(decode_cursor(s).ok_or("`cursor` is not one of ours")?),
            _ => return Err("`cursor` is text".into()),
        };
        let limit = match &args["limit"] {
            Value::Null => DEFAULT_LIMIT,
            v => v
                .as_u64()
                .map(|n| n as usize)
                .filter(|n| (1..=MAX_LIMIT).contains(n))
                .ok_or_else(|| format!("`limit` is 1 to {MAX_LIMIT}"))?,
        };
        Ok(Query {
            from_ms,
            to_ms,
            groups,
            q,
            cursor,
            limit,
        })
    }

    /// Whether `row` is in the groups asked for and matches `q`.
    pub fn keeps(&self, row: &Row) -> bool {
        self.groups.as_ref().is_none_or(|g| g.contains(row.group))
            && self.q.as_deref().is_none_or(|q| row.matches(q))
    }
}

/// The cursor after a row: its `at_ms` and id, opaque.
pub fn encode_cursor(at_ms: i64, id: &str) -> String {
    pigeon_core::webauthn::b64url(format!("{at_ms}:{id}").as_bytes())
}

/// The `at_ms` and id a cursor holds.
pub fn decode_cursor(s: &str) -> Option<(i64, String)> {
    let raw = pigeon_core::webauthn::unb64url(s).ok()?;
    let raw = String::from_utf8(raw).ok()?;
    let (at, id) = raw.split_once(':')?;
    Some((at.parse().ok()?, id.to_string()))
}

/// Newest first; the same time by id, descending, so paging is stable.
pub fn sort(rows: &mut [Row]) {
    rows.sort_by(|a, b| (b.at_ms, &b.id).cmp(&(a.at_ms, &a.id)));
}

/// One page of `rows`: those in the range, groups and text asked for, newest first, after the
/// cursor; and the cursor after the page, or `None` at the end.
pub fn page(mut rows: Vec<Row>, query: &Query) -> (Vec<Row>, Option<String>) {
    rows.retain(|r| r.overlaps(query.from_ms, query.to_ms) && query.keeps(r));
    sort(&mut rows);
    if let Some((at, id)) = &query.cursor {
        rows.retain(|r| (r.at_ms, &r.id) < (*at, id));
    }
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let next = more
        .then(|| rows.last().map(|r| encode_cursor(r.at_ms, &r.id)))
        .flatten();
    (rows, next)
}

/// Splits `rows` into what is pinned (live work and pending approvals) and the rest.
pub fn split_pinned(rows: Vec<Row>) -> (Vec<Row>, Vec<Row>) {
    rows.into_iter().partition(|r| r.live)
}

/// Of `ids`, the spaces the timeline covers: just `instance` when given (refused unless the
/// person is viewer or above there), else every space the person is a member of.
pub fn spaces(access: &Access, instance: Option<&str>) -> std::result::Result<Vec<String>, String> {
    match instance.filter(|i| !i.is_empty()) {
        Some(i) => {
            let id = crate::membership::key(i);
            if !access.instances.iter().any(|x| x == id) {
                return Err(format!("no space `{i}`"));
            }
            match access.role(id) {
                Some(_) => Ok(vec![id.to_string()]),
                None => Err(crate::membership::refusal(id, Role::Viewer, None)),
            }
        }
        None => Ok(access
            .visible(access.instances.iter().map(String::as_str))
            .into_iter()
            .map(str::to_string)
            .collect()),
    }
}

// ---- Summary ----

/// The start and end of `range` ending at `now_ms`; `all` starts at 0 until the data says when.
pub fn range_bounds(range: &str, now_ms: i64) -> Option<(i64, i64)> {
    let days = match range {
        "1d" => 1,
        "7d" => 7,
        "31d" => 31,
        "all" => return Some((0, now_ms)),
        _ => return None,
    };
    Some((now_ms - days * DAY_MS, now_ms))
}

/// The UTC day of `ms`, such as `2026-12-01`.
pub fn day_of(ms: i64) -> String {
    let z = ms.div_euclid(DAY_MS) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The start of UTC day `day` (`YYYY-MM-DD`) in ms.
pub fn day_ms(day: &str) -> Option<i64> {
    let mut parts = day.get(..10)?.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * DAY_MS)
}

/// Every UTC day from `from_ms` to `to_ms`, oldest first (at most about 11 years).
pub fn days_between(from_ms: i64, to_ms: i64) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = from_ms.div_euclid(DAY_MS) * DAY_MS;
    while at <= to_ms && out.len() < 4_000 {
        out.push(day_of(at));
        at += DAY_MS;
    }
    out
}

const BREAKDOWN_LIMIT: usize = 8;

#[derive(Default)]
struct Breakdown<'a> {
    by_outcome: BTreeMap<&'a str, usize>,
    by_space: BTreeMap<&'a str, usize>,
    by_tool: BTreeMap<&'a str, usize>,
    failure_reasons: BTreeMap<&'a str, usize>,
}

fn ranked(counts: BTreeMap<&str, usize>) -> Value {
    let mut entries: Vec<_> = counts.into_iter().collect();
    entries.sort_unstable_by(|(a, n), (b, m)| m.cmp(n).then_with(|| a.cmp(b)));
    json!(
        entries
            .into_iter()
            .take(BREAKDOWN_LIMIT)
            .map(|(key, count)| { json!({ "key": key, "count": count }) })
            .collect::<Vec<_>>()
    )
}

fn fact_value<'a>(row: &'a Row, name: &str) -> Option<&'a str> {
    row.facts
        .iter()
        .find(|(label, value)| label == name && !value.is_empty())
        .map(|(_, value)| value.as_str())
}

// Only decided approvals put a structured execution status in the Outcome fact.
// Ingest uses that fact for formatted detail, not a state.
fn summary_outcome(row: &Row) -> &str {
    if row.kind == "approval"
        && let Some(status @ ("running" | "done" | "failed")) = fact_value(row, "Outcome")
    {
        return status;
    }
    &row.state
}

/// Only structured status codes can name a reason for rows other than failed approvals.
fn failure_reason(outcome: &str) -> Option<&'static str> {
    match outcome {
        "failed" | "error" | "gone" | "broken" => Some("failed"),
        "timed_out" => Some("timed_out"),
        "over_budget" | "stopped_at_cap" => Some("limit_reached"),
        "test_failed" => Some("tests_failed"),
        "deploy_failed" => Some("deploy_failed"),
        "refused" | "merge_refused" | "rebase_refused" => Some("refused"),
        _ => None,
    }
}

/// Keep the chart's top-level thread counts, spans and events. Breakdowns count individual
/// records, including folded runs and approvals, once per space and row id in the range.
pub fn summary_groups(rows: &[Row], from: i64, to: i64) -> Value {
    let mut breakdowns: BTreeMap<&str, Breakdown<'_>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut pending: Vec<_> = rows.iter().rev().collect();
    while let Some(r) = pending.pop() {
        pending.extend(r.approved_by.as_deref());
        pending.extend(r.children.iter().rev());
        // at_ms is also the thread's sort key. A newer child must not pull an old,
        // finished record into the breakdown.
        let end = r.ended_ms.or_else(|| (!r.live).then_some(r.started_ms));
        if r.started_ms > to || end.is_some_and(|end| end < from) {
            continue;
        }
        if !seen.insert((r.instance.as_str(), r.id.as_str())) {
            continue;
        }
        let b = breakdowns.entry(r.group).or_default();
        let outcome = summary_outcome(r);
        let tool = fact_value(r, "Tool").unwrap_or(r.kind);
        *b.by_outcome.entry(outcome).or_default() += 1;
        *b.by_space.entry(&r.instance).or_default() += 1;
        *b.by_tool.entry(tool).or_default() += 1;
        let reason = match (r.kind, outcome) {
            ("approval", "failed") => r.approval_failure.or(Some("failed")),
            ("card", "failed") => Some("check_failed"),
            _ => failure_reason(outcome).or_else(|| failure_reason(&r.state)),
        };
        if let Some(reason) = reason {
            *b.failure_reasons.entry(reason).or_default() += 1;
        }
    }

    let mut out = Map::new();
    for g in GROUPS {
        let mine: Vec<&Row> = rows
            .iter()
            .filter(|r| r.group == *g && r.overlaps(from, to))
            .collect();
        let b = breakdowns.remove(g).unwrap_or_default();
        let (spans, events): (Vec<&Row>, Vec<&Row>) = mine
            .iter()
            .partition(|r| matches!(r.kind, "ingest" | "landing" | "agent_run" | "ci_job"));
        out.insert(
            g.to_string(),
            json!({
                "count": mine.len(),
                "spans": spans.iter().map(|r| json!({
                    "id": r.id, "start_ms": r.started_ms, "end_ms": r.end(), "tone": r.tone,
                })).collect::<Vec<_>>(),
                "events": events.iter().map(|r| json!({
                    "id": r.id, "at_ms": r.at_ms, "tone": r.tone,
                })).collect::<Vec<_>>(),
                "breakdown": {
                    "by_outcome": ranked(b.by_outcome),
                    "by_space": ranked(b.by_space),
                    "by_tool": ranked(b.by_tool),
                    "failure_reasons": ranked(b.failure_reasons),
                },
            }),
        );
    }
    Value::Object(out)
}

/// Group keys affected by the reported source gaps. The per-space fallback for Data
/// does not use stored rollups, so it does not depend on cost_daily.
pub fn summary_incomplete(unavailable: &[Value], data_from_cost: bool) -> Vec<&'static str> {
    let mut groups = BTreeSet::new();
    for u in unavailable {
        let source = u["source"].as_str().unwrap_or_default();
        let source = source.split_once(" (").map_or(source, |(name, _)| name);
        let affected: &[&str] = match source {
            "spaces" | "instance_record" => &["sites", "data"],
            crate::jobs::LIST => &["data"],
            "site_releases" => &["sites"],
            "ci_jobs" | "land_list" | "ai_agents_status" => &["platform"],
            "approvals_list" | "app_cards" | "approvals" => &["appr"],
            "cost_daily" | "stored rollups" if data_from_cost => COST_GROUPS,
            "cost_daily" | "stored rollups" | "billable usage" => &["sites", "platform"],
            "AI Gateway" | "agent roles" | "Anthropic" | "model cost" => &["platform"],
            _ => &[],
        };
        groups.extend(affected.iter().copied());
    }
    GROUPS
        .iter()
        .copied()
        .filter(|g| groups.contains(g))
        .collect()
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// Adds every `by_day` of `entries` (each `{by_day: {day: usd}}`) into `into`.
fn add_days(into: &mut BTreeMap<String, f64>, entries: &[Value]) {
    for e in entries {
        for (day, usd) in e["by_day"].as_object().into_iter().flatten() {
            *into.entry(day.clone()).or_default() += usd.as_f64().unwrap_or(0.0);
        }
    }
}

/// Where cost comes from, for [`cost_summary`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostScope {
    /// The person may see platform-wide cost (viewer on the home space), so Sites and Platform
    /// are shown, from `cost_daily`.
    pub platform: bool,
    /// Data's cost may be taken from `cost_daily`'s groups (every space, for an admin); else it
    /// is the runs' own estimates in `rows`.
    pub data_from_cost: bool,
}

/// The cost by group over `days`, from a `cost_daily` answer (when the person may see it) and
/// the ingest runs in `rows`. With `cost_daily`'s `groups`, each group is taken as it is;
/// without, Platform is its Cloudflare lines (and the model gateway's logs when model cost is
/// there) and Data the runs' estimates.
pub fn cost_summary(
    cost: Option<&Value>,
    days: &[String],
    rows: &[Row],
    scope: CostScope,
) -> Value {
    let wanted: BTreeSet<&str> = days.iter().map(String::as_str).collect();
    let cost = cost.filter(|_| scope.platform);
    let model_excluded = cost.is_none_or(|c| {
        c["anthropic"].is_null()
            || list(&c["unavailable"], "")
                .iter()
                .any(|u| u["source"] == "Anthropic")
    });
    let mut by: BTreeMap<&str, BTreeMap<String, f64>> = BTreeMap::new();
    let groups = cost.and_then(|c| c["groups"].as_object());
    if let Some(c) = cost {
        let platform = by.entry("platform").or_default();
        match groups {
            Some(g) => add_days(platform, std::slice::from_ref(&g["platform"])),
            None => {
                add_days(platform, list(&c["cloudflare"]["lines"], ""));
                if !model_excluded {
                    add_days(platform, list(&c["ai_gateway"]["by_model"], ""));
                }
            }
        }
        if let Some(g) = groups {
            add_days(
                by.entry("sites").or_default(),
                std::slice::from_ref(&g["sites"]),
            );
        }
    }
    let mut estimated: BTreeMap<String, f64> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.kind == "ingest") {
        for run in std::iter::once(r).chain(r.children.iter()) {
            if let Some(usd) = run.usd {
                *estimated.entry(day_of(run.started_ms)).or_default() += usd;
            }
        }
    }
    let data = by.entry("data").or_default();
    if let Some(g) = groups.filter(|_| scope.data_from_cost) {
        add_days(data, std::slice::from_ref(&g["data"]));
        data.retain(|_, v| *v != 0.0);
    }
    for (day, usd) in estimated {
        data.entry(day).or_insert(usd);
    }
    let mut by_group = Map::new();
    let mut total = 0.0;
    for g in COST_GROUPS {
        let days: BTreeMap<String, f64> = by
            .get(g)
            .into_iter()
            .flatten()
            .filter(|(d, v)| wanted.contains(d.as_str()) && **v != 0.0)
            .map(|(d, v)| (d.clone(), round6(*v)))
            .collect();
        let sum = round6(days.values().sum());
        total += sum;
        by_group.insert(g.to_string(), json!({ "total": sum, "by_day": days }));
    }
    json!({
        "total": round6(total),
        "stored_from": cost.and_then(|c| text(&c["stored_from"])),
        "by_group": by_group,
        "model_cost": if model_excluded { "excluded" } else { "included" },
        "per_space": cost.is_none(),
    })
}

/// The `cost_daily` range to ask for a summary's range, and the one to ask when that is
/// refused.
pub fn cost_range(range: &str) -> (&'static str, &'static str) {
    match range {
        "1d" | "7d" => ("7d", "7d"),
        "31d" => ("31d", "all"),
        _ => ("all", "all"),
    }
}

// ---- Gathering ----

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

fn now_ms() -> i64 {
    worker::js_sys::Date::now() as i64
}

/// `work`, or an error once `ms` has passed.
async fn within<T>(ms: u64, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    let limit = worker::Delay::from(std::time::Duration::from_millis(ms));
    futures_util::pin_mut!(work);
    futures_util::pin_mut!(limit);
    match futures_util::future::select(work, limit).await {
        futures_util::future::Either::Left((v, _)) => v,
        futures_util::future::Either::Right(_) => {
            Err(bad(format!("no answer within {:.1} s", ms as f64 / 1000.0)))
        }
    }
}

/// `args` for `tool`, narrowed to a range starting at `since` (`jobs_list` and `land_list` take
/// it) when the person may pass it: an operator of the space the tool reads may pass any
/// argument; anyone else only what the console reads the tool with
/// ([`crate::console::ops::allowed`]), so a viewer reads the tool whole rather than be refused.
/// Never a null `since`. Pure.
pub fn narrowed(tool: &str, mut args: Value, since: Option<i64>, operator: bool) -> Value {
    let Some(since) = since.filter(|s| *s > 0) else {
        return args;
    };
    if !matches!(tool, crate::jobs::LIST | "land_list") {
        return args;
    }
    let plain = args.clone();
    args["since"] = json!(since);
    if operator || crate::console::ops::allowed(tool, &args) {
        args
    } else {
        plain
    }
}

fn missing(source: &str, why: impl std::fmt::Display) -> Value {
    json!({ "source": source, "why": why.to_string() })
}

/// What the sources answered: the rows (threads folded, actions added, approvals attached) and
/// the sources that did not answer.
struct Gathered {
    rows: Vec<Row>,
    unavailable: Vec<Value>,
    access: Access,
    instances: Vec<String>,
}

/// Reads every source for `instances` (`groups`: only those groups' sources, approvals always,
/// for the runs they started and what waits).
async fn gather(
    cx: &Context<'_>,
    args: &Value,
    since: Option<i64>,
    groups: Option<&BTreeSet<&'static str>>,
) -> Result<Gathered> {
    let person = cx
        .caller
        .and_then(crate::users::person_of)
        .ok_or_else(|| bad("the timeline is a person's, or an app's acting for one"))?;
    let access = crate::membership::access(cx.env, &person.id).await?;
    let asked = cx
        .instance
        .map(|s| s.instance())
        .or_else(|| args["instance"].as_str());
    let instances = spaces(&access, asked).map_err(bad)?;
    let wants = |g: &str| groups.is_none_or(|s| s.contains(g));
    let home = access
        .home
        .clone()
        .filter(|h| instances.iter().any(|i| i == h));

    // Per space: the records, to know which spaces have ingest and a site.
    let (read, over) = instances.split_at(instances.len().min(MAX_SPACES));
    let mut unavailable = Vec::new();
    let records = if wants("data") || wants("sites") {
        let reads = futures_util::future::join_all(
            read.iter()
                .map(|id| async move { (id.clone(), crate::instances::one(cx.env, id).await) }),
        );
        match within(SOURCE_MS, async { Ok(reads.await) }).await {
            Ok(records) => records
                .into_iter()
                .filter_map(|(id, record)| match record {
                    Ok(Some(record)) => Some((id, record)),
                    Ok(None) => {
                        unavailable.push(missing(
                            &format!("instance_record ({id})"),
                            "no approved record",
                        ));
                        None
                    }
                    Err(e) => {
                        unavailable.push(missing(&format!("instance_record ({id})"), e));
                        None
                    }
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                unavailable.push(missing("instance_record", e));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let since = since.filter(|s| *s > 0);
    let bound = |tool: &str, extra: Value| -> Vec<(String, Value)> {
        records
            .iter()
            .filter_map(|(id, rec)| {
                let extra = narrowed(tool, extra.clone(), since, operator(&access, id));
                let args =
                    crate::instances::tools::bind_global(id, Some(rec), tool, &extra).ok()?;
                Some((id.clone(), args))
            })
            .collect()
    };
    let jobs_calls = if wants("data") {
        bound(crate::jobs::LIST, json!({}))
    } else {
        Vec::new()
    };
    let site_calls = if wants("sites") {
        bound("site_releases", json!({ "limit": 50 }))
    } else {
        Vec::new()
    };
    let per_space = |tool: &'static str, calls: Vec<(String, Value)>| async move {
        let all = calls.into_iter().map(|(id, args)| async move {
            let v = within(SOURCE_MS, crate::dispatch(cx, tool, &args)).await;
            (id, v)
        });
        futures_util::future::join_all(all).await
    };
    let platform = home.is_some() && wants("platform");
    let on_home = home.as_deref().is_some_and(|h| operator(&access, h));
    let land_args = narrowed("land_list", json!({ "limit": 50 }), since, on_home);
    let landings = async {
        if !platform {
            return None;
        }
        let ci_args = json!({ "limit": 200 });
        let (l, c) = futures_util::future::join(
            within(SOURCE_MS, crate::dispatch(cx, "land_list", &land_args)),
            within(SOURCE_MS, crate::dispatch(cx, "ci_jobs", &ci_args)),
        )
        .await;
        Some((l, c))
    };
    let agents = async {
        if !platform {
            return None;
        }
        let a = json!({ "limit": 100, "brief": "line", "report": false });
        Some(within(SOURCE_MS, crate::dispatch(cx, "ai_agents_status", &a)).await)
    };
    let none = json!({});
    // Read the retained approval window even for a short timeline range: an in-range step
    // can belong to an older root. Paging applies the requested range after folding.
    let decided_since = now_ms() - 31 * DAY_MS;
    let approvals = futures_util::future::join3(
        within(SOURCE_MS, crate::dispatch(cx, "approvals_list", &none)),
        within(
            SOURCE_MS,
            crate::approvals::decided_for(cx.env, person, decided_since),
        ),
        within(SOURCE_MS, crate::cards::for_person(cx.env, person, None)),
    );
    let (jobs, sites, landings, agents, approvals) = futures_util::future::join5(
        per_space(crate::jobs::LIST, jobs_calls),
        per_space("site_releases", site_calls),
        landings,
        agents,
        approvals,
    )
    .await;

    if !over.is_empty() && (wants("data") || wants("sites")) {
        unavailable.push(missing(
            "spaces",
            format!(
                "only the first {MAX_SPACES} of {} spaces were read",
                instances.len()
            ),
        ));
    }
    let mut rows = Vec::new();
    for (id, v) in jobs {
        match v {
            Ok(v) => rows.extend(ingest_rows(&id, &v)),
            Err(e) => unavailable.push(missing(&format!("{} ({id})", crate::jobs::LIST), e)),
        }
    }
    for (id, v) in sites {
        match v {
            Ok(v) => rows.extend(release_rows(&id, &v)),
            Err(e) => unavailable.push(missing(&format!("site_releases ({id})"), e)),
        }
    }
    if let (Some(h), Some((l, c))) = (home.as_deref(), landings) {
        let ci = c.unwrap_or_else(|e| {
            unavailable.push(missing("ci_jobs", e));
            Value::Null
        });
        match l {
            Ok(l) => rows.extend(landing_rows(h, &l, &ci)),
            Err(e) => unavailable.push(missing("land_list", e)),
        }
    }
    if let (Some(h), Some(a)) = (home.as_deref(), agents) {
        match a {
            Ok(a) => rows.extend(agent_rows(h, &a)),
            Err(e) => unavailable.push(missing("ai_agents_status", e)),
        }
    }
    let fallback_home = access.home.clone().unwrap_or_default();
    let (listing, decided, cards) = approvals;
    match &listing {
        Ok(listing) => rows.extend(pending_rows(listing, &fallback_home)),
        Err(e) => unavailable.push(missing("approvals_list", e)),
    }
    // Approval cards are pinned with the card on the row; `approvals_list` leaves them out.
    match cards {
        Ok(cards) => rows.extend(card_rows(&cards)),
        Err(e) => unavailable.push(missing("app_cards", e)),
    }
    // Decided approvals: `approvals::decided_for` (kept 31 days); when it can't be read, what
    // ran on approval in the last day, from `approvals_list`.
    let decided = match decided {
        Ok(d) => Some(d),
        Err(e) => {
            unavailable.push(missing("approvals (decided)", e));
            listing.as_ref().ok().map(decided_from_recent)
        }
    };
    rows.retain(|r| instances.contains(&r.instance));
    if let Some(decided) = decided {
        let next = decided
            .iter()
            .filter_map(|d| Some((d["id"].as_str()?, d["next"].as_str()?)))
            .collect();
        let mut approved = decided_rows(&decided, &fallback_home);
        approved.retain(|(_, r)| instances.contains(&r.instance));
        attach(&mut rows, approved, &next);
    }
    if let Some(g) = groups {
        // Approvals were read for what they attach to; their own rows only when asked for.
        rows.retain(|r| g.contains(r.group) || r.live);
    }
    let home_id = access.home.clone();
    for r in &mut rows {
        add_actions(r, &access, home_id.as_deref());
    }
    Ok(Gathered {
        rows,
        unavailable,
        access,
        instances,
    })
}

/// Adds the follow-up plans to the finished ingest threads of `page` the person may plan on,
/// reading each one's newest run (at most [`MAX_PLANS`], within [`PLAN_MS`] together).
async fn add_plans(cx: &Context<'_>, access: &Access, page: &mut [Row]) {
    let wanted: Vec<(usize, String, String)> = page
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == "ingest" && !r.live && operator(access, &r.instance))
        .take(MAX_PLANS)
        .map(|(i, r)| (i, r.instance.clone(), newest_run(r).to_string()))
        .collect();
    if wanted.is_empty() {
        return;
    }
    let reads = wanted.into_iter().map(|(i, instance, run)| async move {
        let args = json!({ "instance": instance, "id": run });
        let v = crate::dispatch(cx, crate::jobs::GET, &args).await;
        (i, instance, run, v)
    });
    let got = within(PLAN_MS, async {
        Ok(futures_util::future::join_all(reads).await)
    })
    .await
    .unwrap_or_default();
    for (i, instance, run, v) in got {
        if let (Ok(detail), Some(row)) = (v, page.get_mut(i)) {
            row.actions
                .extend(ingest_plan_actions(&instance, &run, &detail));
        }
    }
}

async fn timeline_list(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let query = Query::parse(args).map_err(bad)?;
    let g = gather(cx, args, Some(query.from_ms), query.groups.as_ref()).await?;
    let (pinned, rest) = split_pinned(g.rows);
    let (mut rows, cursor) = page(rest, &query);
    add_plans(cx, &g.access, &mut rows).await;
    let mut out = json!({
        "from_ms": query.from_ms,
        "to_ms": query.to_ms,
        "instances": g.instances,
        "rows": rows,
        "cursor": cursor,
        "unavailable": g.unavailable,
    });
    if query.cursor.is_none() {
        let mut pinned: Vec<Row> = pinned.into_iter().filter(|r| query.keeps(r)).collect();
        sort(&mut pinned);
        out["pinned"] = json!(pinned);
    }
    Ok(out)
}

async fn timeline_summary(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let range = args["range"].as_str().unwrap_or("7d");
    let now = now_ms();
    let (from, to) =
        range_bounds(range, now).ok_or_else(|| bad(format!("`range` is {}", RANGES.join(", "))))?;
    let g = gather(cx, args, Some(from), None).await?;
    let mut unavailable = g.unavailable;
    let platform = g
        .access
        .home
        .as_deref()
        .is_some_and(|h| g.access.role(h).is_some());
    let cost = if platform {
        let (first, second) = cost_range(range);
        let ask = |r: &str| json!({ "range": r });
        let mut v = within(SOURCE_MS, crate::dispatch(cx, "cost_daily", &ask(first))).await;
        if v.is_err() && first != second {
            v = within(SOURCE_MS, crate::dispatch(cx, "cost_daily", &ask(second))).await;
        }
        match v {
            Ok(v) => {
                unavailable.extend(list(&v["unavailable"], "").iter().cloned());
                Some(v)
            }
            Err(e) => {
                unavailable.push(missing("cost_daily", e));
                None
            }
        }
    } else {
        None
    };
    let from = if range == "all" {
        let stored = cost
            .as_ref()
            .and_then(|c| c["stored_from"].as_str())
            .and_then(day_ms);
        g.rows
            .iter()
            .filter(|r| r.overlaps(from, to))
            .map(|r| r.started_ms)
            .filter(|t| *t > 0)
            .chain(stored)
            .min()
            .unwrap_or(now - 31 * DAY_MS)
    } else {
        from
    };
    let groups = summary_groups(&g.rows, from, to);
    let rows: Vec<_> = g
        .rows
        .into_iter()
        .filter(|r| r.overlaps(from, to))
        .collect();
    let days = days_between(from, to);
    let scope = CostScope {
        platform,
        data_from_cost: g.access.admin && args["instance"].as_str().is_none_or(str::is_empty),
    };
    Ok(json!({
        "range": range,
        "from_ms": from,
        "to_ms": to,
        "days": days,
        "groups": groups,
        "incomplete": summary_incomplete(&unavailable, scope.data_from_cost),
        "cost": cost_summary(cost.as_ref(), &days, &rows, scope),
        "unavailable": unavailable,
    }))
}

/// Runs `tool`, one of [`tools`].
pub async fn call(cx: &Context<'_>, tool: &str, args: &Value) -> Result<Value> {
    match tool {
        LIST => timeline_list(cx, args).await,
        SUMMARY => timeline_summary(cx, args).await,
        other => Err(crate::unknown(other)),
    }
}
