//! The public repo's boundary (AGENTS.md › Public repo): a scan that finds instance-identifying
//! text in what is about to enter the repository, so it can be refused before it lands.
//!
//! The scan is pure. It takes [`Rules`] (a deny-list of exact strings, which the platform
//! derives at runtime from the records it holds and never commits, plus generic patterns) and
//! text: a unified diff, a file's old and new content, a commit message, or the commits of a
//! pack. It answers [`Finding`]s, each a file, a line and a [`Kind`], and never the text that
//! matched: a refusal must not repeat what it refuses.
//!
//! - **Deny-list.** Each term matches case-insensitively, on word-ish boundaries: the bytes on
//!   either side are not ASCII letters or digits (`-`, `_`, `.` and `/` are boundaries). A term
//!   inside a `github.com/<owner>/<repo>` URL's owner or repo is exempt: there it names a GitHub
//!   user or repository, which is public. Platform names and generic words never become terms
//!   ([`exempt_term`]), nor do words made of the platform's own vocabulary ([`Vocabulary`],
//!   derived at run time from the Workers map) or on the owner's private exempt list; the
//!   owner's private extra terms are denied like the records' own ([`Rules::derive`], [`Lists`]).
//! - **32-hex ids** (account ids and the like), unless a placeholder: mostly zeros, such as
//!   `00000000000000000000000000000001`, or a short repeated run.
//! - **Email addresses**, except placeholders (`*@example.test`, `*.test`, `*.example`, …), the
//!   bots' own identities ([`BOT_EMAILS`]), no-reply addresses and GitHub's no-reply domain. In a
//!   commit message, a trailer naming a scanned commit's author or committer (such as
//!   `Co-Authored-By:`) is exempt too: authorship is exempt.
//! - **Personal-looking object paths**: an export named for a person (`takeout-<name>`), a home
//!   directory (`/Users/<name>/`, `/home/<name>/`).
//! - **Claude session ids** (`session_` and an id) in prose; the `Claude-Session:` trailer
//!   commits carry is exempt.
//!
//! What a commit adds is what is scanned: a line counts as added when the file's old content
//! did not hold it, so moving a line is not a finding, and removing one never is.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;

use crate::pack::{self, Objects};
use crate::rebase;

/// What a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A term of the deny-list: an instance, person, account, bucket, connection, domain or
    /// address the platform holds.
    DenyList,
    /// A 32-character hex id that is not a placeholder.
    HexId,
    /// An email address that is neither a placeholder nor a bot's.
    Email,
    /// A path that looks personal: an export or home directory named for someone.
    PersonalPath,
    /// A Claude session id (`session_…`) outside the `Claude-Session:` commit trailer.
    SessionId,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::DenyList => "deny-list",
            Kind::HexId => "hex-id",
            Kind::Email => "email",
            Kind::PersonalPath => "personal-path",
            Kind::SessionId => "session-id",
        }
    }
}

/// One finding: where, and what kind. Never the matched text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Finding {
    /// The file's path, or `commit <id> message` for a commit message.
    pub file: String,
    /// The line, from 1, in the file as the commit has it (or in the message).
    pub line: usize,
    pub kind: Kind,
    /// The commit it was found in, when scanning commits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Names that are the platform's own or too generic to identify anyone: never deny-list terms,
/// whatever record holds them.
const EXEMPT_TERMS: &[&str] = &[
    "pigeon",
    "pigeon.dev",
    "proxy.pigeon.dev",
    "platform.pigeon.dev",
    "pigeon-security",
    "claude",
    "codex",
    "openai",
    "anthropic",
    "cloudflare",
    "github",
    "admin",
    "owner",
    "person",
    "user",
    "users",
    "home",
    "blog",
    "site",
    "sites",
    "docs",
    "data",
    "main",
    "test",
    "www",
    "default",
    "backup",
    "source",
    "platform",
    "worker",
    "public",
    "private",
    "personal",
    "example",
];

/// The bots' own addresses: commit identities, not people.
pub const BOT_EMAILS: &[&str] = &[
    "noreply@anthropic.com",
    "codex@openai.com",
    "land@pigeon.dev",
    "ai-agents@pigeon.dev",
    "noreply@github.com",
];

/// Home directories that name no one.
const GENERIC_HOMES: &[&str] = &[
    "runner",
    "user",
    "username",
    "ubuntu",
    "root",
    "node",
    "builder",
    "vscode",
    "codespace",
    "me",
    "you",
    "your-name",
    "yourname",
    "name",
    "example",
    "shared",
    "admin",
    "agent",
    "claude",
    "codex",
];

/// Whether `term` (lowercase) never goes on the deny-list: a platform name, a generic word,
/// anything under `pigeon.dev`, a placeholder, or shorter than four characters.
pub fn exempt_term(term: &str) -> bool {
    term.chars().count() < 4
        || EXEMPT_TERMS.contains(&term)
        || term.starts_with("pigeon-")
        || term.starts_with("pigeon.")
        || term.ends_with(".pigeon.dev")
        || term.contains("example")
        || (term.len() < 6 && term.bytes().all(|b| b.is_ascii_digit()))
}

/// What a scan looks for: the deny-list and the generic patterns.
#[derive(Clone, Debug, Default)]
pub struct Rules {
    /// Lowercase, deduplicated, longest first.
    terms: Vec<String>,
}

impl Rules {
    /// Rules with `terms` as the deny-list: trimmed, lowercased, deduplicated, and each
    /// [`exempt_term`] dropped.
    pub fn new<I, S>(terms: I) -> Rules
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let set: BTreeSet<String> = terms
            .into_iter()
            .map(|t| t.as_ref().trim().to_ascii_lowercase())
            .filter(|t| !exempt_term(t))
            .collect();
        let mut terms: Vec<String> = set.into_iter().collect();
        terms.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        Rules { terms }
    }

    /// The deny-list from where its terms come from ([`Sources`]), the platform's vocabulary
    /// and the owner's lists:
    ///
    /// - `fixed` terms, unless [`exempt_term`];
    /// - `named` terms, unless [`exempt_term`] or exactly a platform identifier;
    /// - `words`, unless [`exempt_term`], a platform identifier, made of the platform's words
    ///   ([`Vocabulary::covers`]) or on the owner's exempt list. A word that is also a whole
    ///   identifier stays, as that identifier;
    /// - every extra term of the owner's, as it is.
    pub fn derive(sources: &Sources, vocabulary: &Vocabulary, lists: &Lists) -> Rules {
        let norm = |t: &String| normalize(t);
        let mut set: BTreeSet<String> = BTreeSet::new();
        set.extend(sources.fixed.iter().map(norm).filter(|t| !exempt_term(t)));
        set.extend(
            sources
                .named
                .iter()
                .map(norm)
                .filter(|t| !exempt_term(t) && !vocabulary.is_id(t)),
        );
        set.extend(sources.words.iter().map(norm).filter(|t| {
            !exempt_term(t)
                && !vocabulary.is_id(t)
                && !vocabulary.covers(t)
                && !lists.exempt.contains(t)
        }));
        set.extend(
            lists
                .terms
                .iter()
                .filter(|t| t.chars().count() >= MIN_EXTRA && !platform_name(t))
                .cloned(),
        );
        let mut terms: Vec<String> = set.into_iter().filter(|t| !t.is_empty()).collect();
        terms.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        Rules { terms }
    }

    /// How many terms the deny-list holds (never which).
    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// How many times a deny-list term occurs in `text`, matched as [`scan_line`] matches it
    /// (ignoring ASCII case, on word boundaries, not as a `github.com/` owner or repo): the
    /// deny-list alone, without the generic patterns. Never which term.
    pub fn deny_count(&self, text: &str) -> usize {
        let lower = text.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        self.terms
            .iter()
            .map(|t| {
                lower
                    .match_indices(t.as_str())
                    .filter(|(at, _)| bounded(bytes, *at, t.len()) && !in_github_url(&lower, *at))
                    .count()
            })
            .sum()
    }
}

/// The approval kind of a change to one of the owner's private lists: approved with the
/// instance owner's passkey only, never under a grant (`approval_grant::NEVER_KINDS`).
pub const LIST_KIND: &str = "privacy_list";
/// The tools that propose a change to each list, the one that applies an approved change, and
/// the one that counts them.
pub const EXEMPT_TOOL: &str = "privacy_exempt_set";
pub const TERMS_TOOL: &str = "privacy_terms_set";
pub const APPLY_TOOL: &str = "privacy_lists_apply";
pub const STATUS_TOOL: &str = "privacy_lists_status";
/// The Directory settings that hold the lists: JSON arrays of lowercase strings. Never
/// committed, logged or answered.
pub const EXEMPT_SETTING: &str = "privacy:exempt";
pub const TERMS_SETTING: &str = "privacy:terms";
/// The shortest extra term: anything shorter matches too much.
pub const MIN_EXTRA: usize = 3;

/// One of the owner's two private lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum List {
    /// Generic words the owner approves as allowed: dropped from the word-derived terms.
    Exempt,
    /// Private terms the owner adds: denied like the records' own.
    Terms,
}

impl List {
    pub fn as_str(self) -> &'static str {
        match self {
            List::Exempt => "exempt",
            List::Terms => "terms",
        }
    }

    pub fn parse(s: &str) -> Option<List> {
        match s {
            "exempt" => Some(List::Exempt),
            "terms" => Some(List::Terms),
            _ => None,
        }
    }

    /// The Directory setting that holds it.
    pub fn setting(self) -> &'static str {
        match self {
            List::Exempt => EXEMPT_SETTING,
            List::Terms => TERMS_SETTING,
        }
    }

    /// The tool that proposes a change to it.
    pub fn tool(self) -> &'static str {
        match self {
            List::Exempt => EXEMPT_TOOL,
            List::Terms => TERMS_TOOL,
        }
    }
}

/// A list entry as kept and compared: trimmed and lowercase.
pub fn normalize(term: &str) -> String {
    term.trim().to_ascii_lowercase()
}

/// The SHA-256 of an entry, normalized, in hex: what approvals, answers and logs show of it
/// (a prefix), never the entry itself.
pub fn term_digest(term: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(normalize(term).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Where the deny-list's terms come from, by what may drop them.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    /// Whole identifiers nothing but the built-in [`exempt_term`] drops: instance ids, people's
    /// display names in full, email addresses, account and other configuration ids.
    pub fixed: Vec<String>,
    /// Whole record identifiers (buckets, connections, zones and domains, accounts) that the
    /// owner's exempt list never drops; dropped only when exactly a platform identifier
    /// ([`Vocabulary::is_id`]).
    pub named: Vec<String>,
    /// Word-derived terms (each word of a person's name, each part of a namespaced id) and the
    /// records' other values (Workers, repositories, projects, templates): dropped when made of
    /// the platform's own vocabulary ([`Vocabulary::covers`]) or on the owner's exempt list.
    pub words: Vec<String>,
}

impl Sources {
    /// Whether `term` (normalized) exactly equals a whole identifier: one the exempt list may
    /// never hold.
    pub fn is_whole(&self, term: &str) -> bool {
        self.fixed
            .iter()
            .chain(&self.named)
            .any(|t| normalize(t) == term)
    }
}

/// The platform's own vocabulary, derived at run time from what the repository already
/// publishes (its Workers, scripts, container classes, queues and source directories, and the
/// templates a record may name): exact identifiers, and the words they are made of.
#[derive(Clone, Debug, Default)]
pub struct Vocabulary {
    ids: BTreeSet<String>,
    words: BTreeSet<String>,
}

/// The alphanumeric pieces of `text`, lowercase.
fn pieces(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(str::to_ascii_lowercase)
}

impl Vocabulary {
    /// An exact platform identifier, and its words.
    pub fn add_id(&mut self, id: &str) {
        let id = normalize(id.trim_end_matches('*').trim_end_matches('/'));
        if id.is_empty() {
            return;
        }
        self.words.extend(pieces(&id));
        self.ids.insert(id);
    }

    /// A path or path pattern: each of its segments, with and without an extension, is an
    /// identifier.
    pub fn add_path(&mut self, path: &str) {
        for segment in path.trim_end_matches('*').split('/') {
            if let Some((stem, _)) = segment.split_once('.') {
                self.add_id(stem);
            }
            self.add_id(segment);
        }
    }

    /// Everything the Workers map names: each Worker's name, script, directory, paths,
    /// queues and container classes, and the map's own path patterns.
    pub fn add_map(&mut self, map: &crate::lanes::Map) {
        for p in map.docs.iter().chain(&map.shared).chain(&map.checks) {
            self.add_path(p);
        }
        for w in &map.workers {
            self.add_id(&w.name);
            self.add_id(&w.script);
            self.add_path(&w.dir);
            for p in &w.paths {
                self.add_path(p);
            }
            for q in w.queues.iter().chain(&w.containers) {
                self.add_id(q);
            }
        }
    }

    /// How many identifiers it holds.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Whether `term` (normalized) is exactly a platform identifier, or one with a version
    /// (`<id>@<n>`, as templates are named).
    pub fn is_id(&self, term: &str) -> bool {
        let base = match term.rsplit_once('@') {
            Some((b, v)) if !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()) => b,
            _ => term,
        };
        self.ids.contains(base)
    }

    /// Whether `term` (normalized) is made only of the platform's words and generic ones: each
    /// of its alphabetic pieces is a vocabulary word or a built-in generic word, and it has at
    /// least one. Digits alone are no part of a name.
    pub fn covers(&self, term: &str) -> bool {
        let mut any = false;
        for p in pieces(term) {
            if p.bytes().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if !(self.words.contains(&p) || EXEMPT_TERMS.contains(&p.as_str())) {
                return false;
            }
            any = true;
        }
        any
    }
}

/// The owner's two lists, normalized.
#[derive(Clone, Debug, Default)]
pub struct Lists {
    pub exempt: BTreeSet<String>,
    pub terms: BTreeSet<String>,
}

impl Lists {
    pub fn new<I, J>(exempt: I, terms: J) -> Lists
    where
        I: IntoIterator<Item = String>,
        J: IntoIterator<Item = String>,
    {
        let clean = |t: String| Some(normalize(&t)).filter(|t| !t.is_empty());
        Lists {
            exempt: exempt.into_iter().filter_map(clean).collect(),
            terms: terms.into_iter().filter_map(clean).collect(),
        }
    }
}

/// Whether `term` is a platform name: never an extra term (it would refuse everything).
fn platform_name(term: &str) -> bool {
    term == "pigeon"
        || term.starts_with("pigeon-")
        || term.starts_with("pigeon.")
        || term.ends_with(".pigeon.dev")
}

/// Why `term` may not be added to `list`, if it may not. The exempt list never holds a whole
/// record identifier (`sources`): those stay denied whatever the owner exempts. An extra term
/// has at least [`MIN_EXTRA`] characters and is not a platform name. Never repeats the term.
pub fn add_refusal(list: List, term: &str, sources: &Sources) -> Option<String> {
    let t = normalize(term);
    if t.is_empty() || t.contains('\n') {
        return Some("the term is empty or spans lines".into());
    }
    match list {
        List::Exempt if sources.is_whole(&t) => Some(
            "the term is exactly a whole record identifier (an instance, a person's full name, \
             an account, bucket, connection, domain or address): those are never exempt"
                .into(),
        ),
        List::Exempt => None,
        List::Terms if t.chars().count() < MIN_EXTRA => {
            Some(format!("an extra term has at least {MIN_EXTRA} characters"))
        }
        List::Terms if platform_name(&t) => Some("an extra term may not be a platform name".into()),
        List::Terms => None,
    }
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// Whether the match at `at..at+len` of `lower` sits on word-ish boundaries.
fn bounded(lower: &[u8], at: usize, len: usize) -> bool {
    (at == 0 || !alnum(lower[at - 1])) && lower.get(at + len).is_none_or(|b| !alnum(*b))
}

/// Whether the match at `at` is a `github.com/` URL's owner or repo segment.
fn in_github_url(lower: &str, at: usize) -> bool {
    let before = &lower[..at];
    if before.ends_with("github.com/") {
        return true;
    }
    // `github.com/<owner>/` then the repo.
    let Some(rest) = before.strip_suffix('/') else {
        return false;
    };
    let owner_start = rest
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
        .map_or(0, |i| i + 1);
    owner_start < rest.len() && rest[..owner_start].ends_with("github.com/")
}

fn deny_hit(lower: &str, rules: &Rules) -> bool {
    let bytes = lower.as_bytes();
    rules.terms.iter().any(|t| {
        lower
            .match_indices(t.as_str())
            .any(|(at, _)| bounded(bytes, at, t.len()) && !in_github_url(lower, at))
    })
}

/// Whether `hex` (32 hex characters) is a placeholder: at least 24 zeros, or a run of at most 16
/// characters repeated.
fn hex_placeholder(hex: &[u8]) -> bool {
    if hex.iter().filter(|b| **b == b'0').count() >= 24 {
        return true;
    }
    [1usize, 2, 4, 8, 16]
        .iter()
        .any(|p| hex.chunks(*p).all(|c| c == &hex[..*p]))
}

fn hex_hit(lower: &[u8]) -> bool {
    let mut i = 0;
    while i < lower.len() {
        if !alnum(lower[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < lower.len() && alnum(lower[i]) {
            i += 1;
        }
        let word = &lower[start..i];
        if word.len() == 32 && word.iter().all(|b| b.is_ascii_hexdigit()) && !hex_placeholder(word)
        {
            return true;
        }
    }
    false
}

fn local_char(b: u8) -> bool {
    alnum(b) || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn domain_char(b: u8) -> bool {
    alnum(b) || matches!(b, b'.' | b'-')
}

/// The email addresses in `lower`, lowercase.
fn emails(lower: &str) -> Vec<&str> {
    let b = lower.as_bytes();
    let mut out = Vec::new();
    for (at, _) in lower.match_indices('@') {
        let mut s = at;
        while s > 0 && local_char(b[s - 1]) {
            s -= 1;
        }
        let mut e = at + 1;
        while e < b.len() && domain_char(b[e]) {
            e += 1;
        }
        while e > at + 1 && matches!(b[e - 1], b'.' | b'-') {
            e -= 1;
        }
        let local = &lower[s..at];
        let domain = &lower[at + 1..e];
        let Some((_, tld)) = domain.rsplit_once('.') else {
            continue;
        };
        if local.is_empty()
            || local.starts_with('.')
            || tld.len() < 2
            || !tld.bytes().all(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        out.push(&lower[s..e]);
    }
    out
}

/// Whether `email` (lowercase) is allowed anywhere: a placeholder, a bot's, a no-reply one.
pub fn email_allowed(email: &str) -> bool {
    let Some((local, domain)) = email.rsplit_once('@') else {
        return true;
    };
    let placeholder_domain = ["example.test", "example.com", "example.org", "example.net"]
        .iter()
        .any(|d| domain == *d || domain.ends_with(&format!(".{d}")))
        || [".test", ".example", ".invalid", ".localhost"]
            .iter()
            .any(|t| domain.ends_with(t));
    placeholder_domain
        || BOT_EMAILS.contains(&email)
        || domain == "users.noreply.github.com"
        || matches!(local, "noreply" | "no-reply" | "git")
}

fn personal_path_hit(lower: &str) -> bool {
    let b = lower.as_bytes();
    for (at, _) in lower.match_indices("takeout-") {
        if b.get(at + 8).is_some_and(|c| c.is_ascii_alphabetic()) {
            return true;
        }
    }
    for dir in ["/users/", "\\users\\", "/home/"] {
        for (at, _) in lower.match_indices(dir) {
            let rest = &lower[at + dir.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            let followed = rest[end..].starts_with(['/', '\\']);
            if followed
                && name.len() >= 2
                && name.bytes().any(|c| c.is_ascii_alphabetic())
                && !GENERIC_HOMES.contains(&name)
            {
                return true;
            }
        }
    }
    false
}

/// Whether `lower` holds a session id, `session_` and 20 or more letters and digits, outside the
/// `Claude-Session:` trailer the commits must carry.
fn session_hit(lower: &str) -> bool {
    if lower.trim_start().starts_with("claude-session:") {
        return false;
    }
    let b = lower.as_bytes();
    lower.match_indices("session_").any(|(at, _)| {
        (at == 0 || !alnum(b[at - 1]))
            && b[at + 8..].iter().take_while(|c| alnum(**c)).count() >= 20
    })
}

/// The kinds found on one line, each once, in [`Kind`] order. `allowed_emails` (lowercase) are
/// exempt from the email pattern, not from the deny-list.
pub fn scan_line_with(line: &str, rules: &Rules, allowed_emails: &[String]) -> Vec<Kind> {
    let lower = line.to_ascii_lowercase();
    let mut out = Vec::new();
    if deny_hit(&lower, rules) {
        out.push(Kind::DenyList);
    }
    if hex_hit(lower.as_bytes()) {
        out.push(Kind::HexId);
    }
    if emails(&lower)
        .into_iter()
        .any(|e| !email_allowed(e) && !allowed_emails.iter().any(|a| a == e))
    {
        out.push(Kind::Email);
    }
    if personal_path_hit(&lower) {
        out.push(Kind::PersonalPath);
    }
    if session_hit(&lower) {
        out.push(Kind::SessionId);
    }
    out
}

/// [`scan_line_with`] with no extra addresses allowed.
pub fn scan_line(line: &str, rules: &Rules) -> Vec<Kind> {
    scan_line_with(line, rules, &[])
}

fn findings_of(
    file: &str,
    lines: impl IntoIterator<Item = (usize, String)>,
    rules: &Rules,
    commit: Option<&str>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    for (line, text) in lines {
        for kind in scan_line(&text, rules) {
            out.push(Finding {
                file: file.to_string(),
                line,
                kind,
                commit: commit.map(str::to_string),
            });
        }
    }
    out
}

/// Every line of `text`, as file `file`.
pub fn scan_text(file: &str, text: &str, rules: &Rules) -> Vec<Finding> {
    findings_of(
        file,
        text.lines()
            .enumerate()
            .map(|(i, l)| (i + 1, l.to_string())),
        rules,
        None,
    )
}

/// The added lines of a unified diff (`git diff` output), by the new file's path and line.
/// Removed and context lines are not scanned; a file's path itself is scanned when it is added
/// or renamed (as line 0).
pub fn scan_diff(diff: &str, rules: &Rules) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut file = String::new();
    let mut line = 0usize;
    let mut in_hunk = false;
    let mut prev = "";
    for raw in diff.lines() {
        let after_minus = prev.starts_with("--- ");
        prev = raw;
        if let Some(rest) = raw.strip_prefix("+++ ").filter(|_| !in_hunk || after_minus) {
            file = rest
                .strip_prefix("b/")
                .unwrap_or(rest)
                .trim_end()
                .to_string();
            in_hunk = false;
            if file != "/dev/null" {
                for kind in scan_line(&file, rules) {
                    out.push(Finding {
                        file: file.clone(),
                        line: 0,
                        kind,
                        commit: None,
                    });
                }
            }
            continue;
        }
        if raw.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if let Some(h) = raw.strip_prefix("@@ ") {
            // `-a,b +c,d @@`: the new side starts at line c.
            line = h
                .split_whitespace()
                .find_map(|p| p.strip_prefix('+'))
                .and_then(|p| p.split(',').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(1);
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if let Some(added) = raw.strip_prefix('+') {
            for kind in scan_line(added, rules) {
                out.push(Finding {
                    file: file.clone(),
                    line,
                    kind,
                    commit: None,
                });
            }
            line += 1;
        } else if raw.starts_with(' ') || raw.is_empty() {
            line += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The lines of `new` that `old` does not hold (as many times), with their line numbers from 1.
pub fn added_lines<'a>(old: Option<&str>, new: &'a str) -> Vec<(usize, &'a str)> {
    let mut have: HashMap<&str, usize> = HashMap::new();
    for l in old.unwrap_or("").lines() {
        *have.entry(l).or_default() += 1;
    }
    let mut out = Vec::new();
    for (i, l) in new.lines().enumerate() {
        match have.get_mut(l) {
            Some(n) if *n > 0 => *n -= 1,
            _ => out.push((i + 1, l)),
        }
    }
    out
}

/// Whether `data` looks binary: a NUL in its first 8000 bytes, as git decides.
pub fn binary(data: &[u8]) -> bool {
    data.iter().take(8000).any(|b| *b == 0)
}

/// The lines `new` adds to `old` in file `file`, scanned.
pub fn scan_change(
    file: &str,
    old: Option<&[u8]>,
    new: &[u8],
    rules: &Rules,
    commit: Option<&str>,
) -> Vec<Finding> {
    let old = old.map(String::from_utf8_lossy);
    let new = String::from_utf8_lossy(new);
    let lines: Vec<(usize, String)> = added_lines(old.as_deref(), &new)
        .into_iter()
        .map(|(n, l)| (n, l.to_string()))
        .collect();
    findings_of(file, lines, rules, commit)
}

/// A commit's parts, read from its raw object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub parents: Vec<String>,
    /// The author's and committer's `Name <email>`, as written.
    pub identities: Vec<String>,
    pub message: String,
}

/// `data`, a commit object's body, read.
pub fn commit_info(data: &[u8]) -> CommitInfo {
    let text = String::from_utf8_lossy(data);
    let (head, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let mut parents = Vec::new();
    let mut identities = Vec::new();
    for l in head.lines() {
        if let Some(p) = l.strip_prefix("parent ") {
            parents.push(p.trim().to_string());
        } else if let Some(who) = l
            .strip_prefix("author ")
            .or_else(|| l.strip_prefix("committer "))
        {
            // `Name <email> <secs> <tz>`: the identity is up to the `>`.
            if let Some(end) = who.rfind('>') {
                identities.push(who[..=end].trim().to_string());
            }
        }
    }
    CommitInfo {
        parents,
        identities,
        message: message.to_string(),
    }
}

/// Whether message line `line` is a trailer naming one of `identities` (`Name <email>`) or a
/// bot: authorship, which is exempt.
fn authorship_trailer(line: &str, identities: &[String]) -> bool {
    let Some((key, value)) = line.split_once(':') else {
        return false;
    };
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    identities.iter().any(|i| i.eq_ignore_ascii_case(value))
        || emails(&lower)
            .first()
            .is_some_and(|e| BOT_EMAILS.contains(e) && value.ends_with('>'))
}

/// Commit `commit`'s message, as file `commit <id> message`. Trailers naming `identities` (the
/// scanned commits' authors and committers) or a bot are exempt, and those identities' emails
/// are allowed elsewhere in the message.
pub fn scan_message(
    commit: &str,
    message: &str,
    identities: &[String],
    rules: &Rules,
) -> Vec<Finding> {
    let file = format!("commit {commit} message");
    let allowed: Vec<String> = identities
        .iter()
        .flat_map(|i| {
            emails(&i.to_ascii_lowercase())
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut out = Vec::new();
    for (i, l) in message.lines().enumerate() {
        if authorship_trailer(l, identities) {
            continue;
        }
        for kind in scan_line_with(l, rules, &allowed) {
            out.push(Finding {
                file: file.clone(),
                line: i + 1,
                kind,
                commit: Some(commit.to_string()),
            });
        }
    }
    out
}

/// What [`scan_commits`] saw.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub findings: Vec<Finding>,
    /// The commits scanned.
    pub commits: usize,
    /// The file changes scanned.
    pub files: usize,
    /// What could not be scanned, and why: binary files, blobs or parents not at hand. Paths and
    /// commit ids only.
    pub skipped: Vec<String>,
}

impl Report {
    pub fn clean(&self) -> bool {
        self.findings.is_empty()
    }
}

/// The blob `id` of `objects`, if it holds it.
fn blob<'a>(objects: &'a Objects, id: &str) -> Option<&'a [u8]> {
    match objects.by_id.get(id) {
        Some((3, data)) => Some(data),
        _ => None,
    }
}

/// The changes `from` → `to` (both commits in `objects` with their trees), scanned: each added
/// or changed file's added lines, and its path when it is new.
fn scan_tree_change(
    objects: &Objects,
    from: &str,
    to: &str,
    rules: &Rules,
    report: &mut Report,
) -> Result<(), String> {
    let changes = rebase::changes(objects, from, to)?;
    for (path, change) in changes {
        let Some((mode, id)) = change else {
            continue;
        };
        if mode == "160000" {
            continue;
        }
        report.files += 1;
        let old_id = pack::path_id(objects, from, &path).ok().flatten();
        if old_id.is_none() {
            for kind in scan_line(&path, rules) {
                report.findings.push(Finding {
                    file: path.clone(),
                    line: 0,
                    kind,
                    commit: Some(to.to_string()),
                });
            }
        }
        let Some(new) = blob(objects, &id) else {
            report
                .skipped
                .push(format!("{path} at {to}: its blob was not at hand"));
            continue;
        };
        if binary(new) {
            report.skipped.push(format!("{path} at {to}: binary"));
            continue;
        }
        let old = old_id.as_deref().and_then(|o| blob(objects, o));
        report
            .findings
            .extend(scan_change(&path, old, new, rules, Some(to)));
    }
    Ok(())
}

/// Scans `commits` (ids in `objects`, with their trees and blobs) and, when `base` is given, the
/// net change from `base` to `tip`: each commit's message, and what each commit with one parent
/// adds to it. A merge's own content is covered by the net change. The parents and `base` must
/// be in `objects` with their trees and blobs for their content to be compared; a commit whose
/// parent is not is listed in `skipped`, its message still scanned.
pub fn scan_commits(
    objects: &Objects,
    commits: &[String],
    base: Option<&str>,
    tip: &str,
    rules: &Rules,
) -> Result<Report, String> {
    let mut report = Report::default();
    let infos: BTreeMap<&str, CommitInfo> = commits
        .iter()
        .filter_map(|c| match objects.by_id.get(c) {
            Some((1, data)) => Some((c.as_str(), commit_info(data))),
            _ => None,
        })
        .collect();
    let identities: Vec<String> = infos
        .values()
        .flat_map(|i| i.identities.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    for c in commits {
        let Some(info) = infos.get(c.as_str()) else {
            report.skipped.push(format!("commit {c}: not at hand"));
            continue;
        };
        report.commits += 1;
        report
            .findings
            .extend(scan_message(c, &info.message, &identities, rules));
        if let [parent] = info.parents.as_slice() {
            if matches!(objects.by_id.get(parent), Some((1, _))) {
                scan_tree_change(objects, parent, c, rules, &mut report)?;
            } else {
                report
                    .skipped
                    .push(format!("commit {c}: its parent is not at hand"));
            }
        } else if info.parents.is_empty() {
            report.skipped.push(format!("commit {c}: a root commit"));
        }
    }
    if let Some(base) = base.filter(|b| *b != tip) {
        if matches!(objects.by_id.get(base), Some((1, _))) {
            scan_tree_change(objects, base, tip, rules, &mut report)?;
        } else {
            report.skipped.push(format!("base {base}: not at hand"));
        }
    }
    report.findings.sort();
    report
        .findings
        .dedup_by(|a, b| a.file == b.file && a.line == b.line && a.kind == b.kind);
    Ok(report)
}

/// The commits of `objects` that `tip` reaches without passing one of `stop` (the base, such as
/// a bundle's prerequisites) or a commit `objects` lacks: the new commits, tip first.
pub fn new_commits(objects: &Objects, tip: &str, stop: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue = vec![tip.to_string()];
    while let Some(c) = queue.pop() {
        if stop.contains(&c) || !seen.insert(c.clone()) {
            continue;
        }
        let Some((1, data)) = objects.by_id.get(&c) else {
            continue;
        };
        queue.extend(commit_info(data).parents);
        out.push(c);
    }
    out
}

/// The findings as one line for a refusal: `path:line (kind)`, at most `max`, then how many
/// more. Never the matched text.
pub fn summary(findings: &[Finding], max: usize) -> String {
    let mut parts: Vec<String> = findings
        .iter()
        .take(max)
        .map(|f| format!("{}:{} ({})", f.file, f.line, f.kind.as_str()))
        .collect();
    if findings.len() > max {
        parts.push(format!("and {} more", findings.len() - max));
    }
    parts.join(", ")
}
