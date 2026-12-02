//! Rewriting a repository's whole history to take strings out of it
//! (docs/plans/history-rewrite.md): every commit's files, file names and message, with a
//! replacement map, keeping each commit's author, committer, dates and shape. Pure: it reads a
//! pack holding the whole history and answers the rewritten objects as a new pack, so the
//! platform can push them with one ref update.
//!
//! A pack of the whole history inflates to far more than a Worker may hold, so [`Store`] keeps
//! the pack as it came (compressed) with an index of its objects, and inflates each object when
//! it is read, keeping recent ones in a cache of bounded size, as git's own delta base cache
//! does.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::pack::{apply_delta, header, hex, inflate, ofs};

/// The approval kind of a history rewrite: approved only by the owner's passkey, and never
/// under a delegation grant ([`crate::approval_grant::NEVER_KINDS`]).
pub const KIND: &str = "history_rewrite";
/// The tools: plan (read-only but for the plan's pack, kept privately), and apply.
pub const PLAN_TOOL: &str = "source_history_rewrite_plan";
pub const APPLY_TOOL: &str = "source_history_rewrite_apply";

/// How much inflated data [`Store`] keeps cached by default.
pub const CACHE_BYTES: usize = 32 * 1024 * 1024;
/// How many leading bytes decide whether a file is binary (a NUL among them), as git decides.
pub const BINARY_PROBE: usize = 8000;
/// The most pairs a replacement map holds.
pub const MAX_PAIRS: usize = 1000;

type Id = [u8; 20];

fn bad(what: &str) -> String {
    format!("the history's pack is malformed: {what}")
}

fn id_of(kind: u8, data: &[u8]) -> Result<Id, String> {
    let name = match kind {
        1 => "commit",
        2 => "tree",
        3 => "blob",
        4 => "tag",
        _ => return Err(bad("unknown object type")),
    };
    let mut h = Sha1::new();
    h.update(format!("{name} {}\0", data.len()).as_bytes());
    h.update(data);
    Ok(h.finalize().into())
}

fn parse_id(s: &str) -> Result<Id, String> {
    let b = s.as_bytes();
    if b.len() != 40 {
        return Err(format!("not an object id: {s:?}"));
    }
    let mut out = [0u8; 20];
    for (i, pair) in b.chunks(2).enumerate() {
        let text = std::str::from_utf8(pair).map_err(|_| format!("not an object id: {s:?}"))?;
        out[i] = u8::from_str_radix(text, 16).map_err(|_| format!("not an object id: {s:?}"))?;
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum Base {
    None,
    Offset(usize),
    Ref(Id),
}

struct Entry {
    /// Where the object's zlib stream starts.
    data_at: usize,
    size: usize,
    base: Base,
    /// 1 to 4 once known (commit, tree, blob, tag); 0 while a delta not yet resolved.
    kind: u8,
    id: Id,
}

/// A pack's objects, read on demand: the pack itself, an index, and a bounded cache.
pub struct Store<'a> {
    pack: &'a [u8],
    entries: Vec<Entry>,
    by_start: HashMap<usize, usize>,
    by_id: HashMap<Id, usize>,
    cache: HashMap<usize, Rc<Vec<u8>>>,
    order: VecDeque<usize>,
    cached: usize,
    budget: usize,
}

impl<'a> Store<'a> {
    /// Indexes `pack`, a whole (not thin) pack, checking its trailer and every object's id,
    /// keeping at most `budget` inflated bytes cached at any time.
    pub fn open(pack: &'a [u8], budget: usize) -> Result<Store<'a>, String> {
        if pack.len() < 32 || pack.get(..4) != Some(b"PACK".as_slice()) {
            return Err(bad("no pack header"));
        }
        let word =
            |at: usize| u32::from_be_bytes([pack[at], pack[at + 1], pack[at + 2], pack[at + 3]]);
        if !matches!(word(4), 2 | 3) {
            return Err(bad("unknown pack version"));
        }
        let count = word(8) as usize;
        let end = pack.len() - 20;
        if Sha1::digest(&pack[..end])[..] != pack[end..] {
            return Err(bad("its trailer does not match"));
        }
        let body = &pack[..end];
        let mut store = Store {
            pack: body,
            entries: Vec::with_capacity(count),
            by_start: HashMap::with_capacity(count),
            by_id: HashMap::with_capacity(count),
            cache: HashMap::new(),
            order: VecDeque::new(),
            cached: 0,
            budget,
        };
        let mut waiting: Vec<usize> = Vec::new();
        let mut at = 12;
        for i in 0..count {
            if at >= end {
                return Err(bad("fewer objects than counted"));
            }
            let start = at;
            let (raw, size, next) = header(body, at)?;
            let (base, data_at) = match raw {
                1..=4 => (Base::None, next),
                6 => {
                    let (back, next) = ofs(body, next)?;
                    let b = start
                        .checked_sub(back)
                        .filter(|b| back > 0 && *b >= 12)
                        .ok_or_else(|| bad("a delta's base is out of range"))?;
                    if !store.by_start.contains_key(&b) {
                        return Err(bad("a delta's base is not an object"));
                    }
                    (Base::Offset(b), next)
                }
                7 => {
                    let raw_id = body
                        .get(next..next + 20)
                        .ok_or_else(|| bad("a delta's base is cut short"))?;
                    let mut id = [0u8; 20];
                    id.copy_from_slice(raw_id);
                    (Base::Ref(id), next + 20)
                }
                _ => return Err(bad("unknown object type")),
            };
            let (data, after) = inflate(body, data_at, size)?;
            store.by_start.insert(start, i);
            store.entries.push(Entry {
                data_at,
                size,
                base,
                kind: 0,
                id: [0; 20],
            });
            if let Base::None = base {
                let id = id_of(raw, &data)?;
                store.entries[i].kind = raw;
                store.entries[i].id = id;
                store.by_id.insert(id, i);
                store.keep(i, Rc::new(data));
            } else if !store.resolve(i)? {
                waiting.push(i);
            }
            at = after;
        }
        if at != end {
            return Err(bad("bytes left after the objects"));
        }
        // Deltas on a base named by id that came later in the pack.
        while !waiting.is_empty() {
            let before = waiting.len();
            let mut still = Vec::new();
            for i in waiting {
                if !store.resolve(i)? {
                    still.push(i);
                }
            }
            if still.len() == before {
                return Err(bad("a delta's base is not in the pack (a thin pack)"));
            }
            waiting = still;
        }
        Ok(store)
    }

    /// Resolves delta `i` when its base is known: its kind and id. False when not yet.
    fn resolve(&mut self, i: usize) -> Result<bool, String> {
        let j = match self.entries[i].base {
            Base::Offset(p) => self.by_start[&p],
            Base::Ref(id) => match self.by_id.get(&id) {
                Some(j) => *j,
                None => return Ok(false),
            },
            Base::None => return Ok(true),
        };
        if self.entries[j].kind == 0 {
            return Ok(false);
        }
        let data = self.data(i, Some(j))?;
        let kind = self.entries[j].kind;
        let id = id_of(kind, &data)?;
        self.entries[i].kind = kind;
        self.entries[i].id = id;
        self.by_id.insert(id, i);
        Ok(true)
    }

    /// Caches `data` as object `i`'s, dropping the oldest to stay within the budget.
    fn keep(&mut self, i: usize, data: Rc<Vec<u8>>) {
        if data.len() > self.budget / 2 || self.cache.contains_key(&i) {
            return;
        }
        while self.cached + data.len() > self.budget {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(d) = self.cache.remove(&old) {
                self.cached -= d.len();
            }
        }
        self.cached += data.len();
        self.order.push_back(i);
        self.cache.insert(i, data);
    }

    /// The base index of entry `i`, which must be resolvable.
    fn base_of(&self, i: usize) -> Result<Option<usize>, String> {
        Ok(match self.entries[i].base {
            Base::None => None,
            Base::Offset(p) => Some(self.by_start[&p]),
            Base::Ref(id) => Some(
                *self
                    .by_id
                    .get(&id)
                    .ok_or_else(|| bad("a delta's base is not in the pack"))?,
            ),
        })
    }

    /// Object `i`'s inflated data, its delta chain applied; `first_base` is its base when the
    /// caller knows it.
    fn data(&mut self, i: usize, first_base: Option<usize>) -> Result<Rc<Vec<u8>>, String> {
        if let Some(d) = self.cache.get(&i) {
            return Ok(Rc::clone(d));
        }
        // The chain down to an object that is cached or whole.
        let mut chain = vec![i];
        let mut next = match first_base {
            Some(b) => Some(b),
            None => self.base_of(i)?,
        };
        let mut data: Option<Rc<Vec<u8>>> = None;
        while let Some(j) = next {
            if let Some(d) = self.cache.get(&j) {
                data = Some(Rc::clone(d));
                break;
            }
            chain.push(j);
            if chain.len() > 10_000 {
                return Err(bad("a delta chain loops"));
            }
            next = self.base_of(j)?;
        }
        let mut data = match data {
            Some(d) => d,
            None => {
                let j = chain.pop().expect("the chain is not empty");
                let e = &self.entries[j];
                let (whole, _) = inflate(self.pack, e.data_at, e.size)?;
                let whole = Rc::new(whole);
                self.keep(j, Rc::clone(&whole));
                whole
            }
        };
        while let Some(j) = chain.pop() {
            let e = &self.entries[j];
            let (delta, _) = inflate(self.pack, e.data_at, e.size)?;
            let out = Rc::new(apply_delta(&data, &delta)?);
            self.keep(j, Rc::clone(&out));
            data = out;
        }
        Ok(data)
    }

    /// How many objects the pack holds.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the pack holds no objects.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The object `id` (40 hex) as its kind (1 commit, 2 tree, 3 blob, 4 tag) and data.
    pub fn get(&mut self, id: &str) -> Result<(u8, Rc<Vec<u8>>), String> {
        self.get_raw(&parse_id(id)?)
    }

    fn get_raw(&mut self, id: &Id) -> Result<(u8, Rc<Vec<u8>>), String> {
        let i = *self
            .by_id
            .get(id)
            .ok_or_else(|| format!("object {} is not in the history", hex(id)))?;
        let kind = self.entries[i].kind;
        Ok((kind, self.data(i, None)?))
    }
}

/// A replacement map ready to apply, and the strings no rewritten object may hold.
pub struct Rules {
    /// Longest first, so a longer string wins over one it contains.
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Lowercase ASCII: the scan ignores ASCII case.
    deny: Vec<Vec<u8>>,
    /// The platform's runtime deny-list ([`crate::privacy::Rules`]), matched as the public
    /// repo's boundary matches it; `None` when only the map's strings are denied.
    privacy: Option<crate::privacy::Rules>,
}

/// Counts only: the map's strings are never printed.
impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Rules({} pairs, {} denied)",
            self.pairs.len(),
            self.deny.len()
        )
    }
}

impl Rules {
    /// The rules of `map` (each real string with its placeholder), denying its real strings and
    /// `deny`. Refused: an empty map or string, a duplicate, and a placeholder that holds a
    /// denied string (the history could never come clean).
    pub fn new(map: &[(String, String)], deny: &[String]) -> Result<Rules, String> {
        if map.is_empty() {
            return Err("the replacement map is empty".into());
        }
        if map.len() > MAX_PAIRS {
            return Err(format!(
                "the replacement map holds more than {MAX_PAIRS} pairs"
            ));
        }
        let mut seen = HashSet::new();
        let mut pairs = Vec::new();
        for (i, (from, to)) in map.iter().enumerate() {
            if from.is_empty() {
                return Err(format!("pair {i} of the replacement map replaces nothing"));
            }
            if from.contains(['\n', '\0']) || to.contains(['\n', '\0']) {
                return Err(format!(
                    "pair {i} of the replacement map holds a newline or NUL"
                ));
            }
            if !seen.insert(from.as_str()) {
                return Err(format!("pair {i} of the replacement map is a duplicate"));
            }
            pairs.push((from.as_bytes().to_vec(), to.as_bytes().to_vec()));
        }
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        let mut deny: Vec<Vec<u8>> = map
            .iter()
            .map(|(f, _)| f.as_str())
            .chain(deny.iter().map(String::as_str))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase().into_bytes())
            .collect();
        deny.sort();
        deny.dedup();
        let rules = Rules {
            pairs,
            deny,
            privacy: None,
        };
        for (i, (_, to)) in map.iter().enumerate() {
            if rules.hits(to.as_bytes()) > 0 {
                return Err(format!(
                    "the placeholder of pair {i} of the replacement map holds a denied string"
                ));
            }
        }
        Ok(rules)
    }

    /// `data` with every real string replaced, left to right and longest first; `None` when
    /// nothing was replaced.
    pub fn apply(&self, data: &[u8]) -> Option<Vec<u8>> {
        let mut firsts = [false; 256];
        for (from, _) in &self.pairs {
            firsts[usize::from(from[0])] = true;
        }
        let mut out: Option<Vec<u8>> = None;
        let mut copied = 0;
        let mut at = 0;
        while at < data.len() {
            if firsts[usize::from(data[at])]
                && let Some((from, to)) = self.pairs.iter().find(|(f, _)| data[at..].starts_with(f))
            {
                let o = out.get_or_insert_with(|| Vec::with_capacity(data.len()));
                o.extend_from_slice(&data[copied..at]);
                o.extend_from_slice(to);
                at += from.len();
                copied = at;
                continue;
            }
            at += 1;
        }
        let mut o = out?;
        o.extend_from_slice(&data[copied..]);
        Some(o)
    }

    /// These rules also denying every term of `privacy`, the platform's runtime deny-list, as
    /// the public repo's boundary matches them. Refused when a placeholder holds one of them.
    pub fn with_privacy(
        mut self,
        map: &[(String, String)],
        privacy: crate::privacy::Rules,
    ) -> Result<Rules, String> {
        for (i, (_, to)) in map.iter().enumerate() {
            if privacy.deny_count(to) > 0 {
                return Err(format!(
                    "the placeholder of pair {i} of the replacement map holds a deny-list term"
                ));
            }
        }
        self.privacy = Some(privacy);
        Ok(self)
    }

    /// How many terms the platform's deny-list adds (never which).
    pub fn privacy_terms(&self) -> usize {
        self.privacy.as_ref().map_or(0, crate::privacy::Rules::len)
    }

    /// How many times a denied string occurs in `data`: the map's strings anywhere, ignoring
    /// ASCII case, and the platform's deny-list terms as the boundary matches them.
    pub fn hits(&self, data: &[u8]) -> usize {
        let platform = match &self.privacy {
            Some(p) if !p.is_empty() => p.deny_count(&String::from_utf8_lossy(data)),
            _ => 0,
        };
        platform + self.own_hits(data)
    }

    /// How many times one of the map's strings (or the extra denied ones) occurs in `data`.
    fn own_hits(&self, data: &[u8]) -> usize {
        let mut firsts = [false; 256];
        for d in &self.deny {
            firsts[usize::from(d[0])] = true;
            firsts[usize::from(d[0].to_ascii_uppercase())] = true;
        }
        let mut n = 0;
        for at in 0..data.len() {
            if !firsts[usize::from(data[at])] {
                continue;
            }
            let rest = &data[at..];
            if self
                .deny
                .iter()
                .any(|d| rest.len() >= d.len() && rest[..d.len()].eq_ignore_ascii_case(d))
            {
                n += 1;
            }
        }
        n
    }

    /// The lowercase hex SHA-256 of the map: each pair as `from`, NUL, `to`, newline, sorted.
    /// What an approval names instead of the map, which it never holds.
    pub fn digest(map: &[(String, String)]) -> String {
        let mut lines: Vec<String> = map.iter().map(|(f, t)| format!("{f}\0{t}\n")).collect();
        lines.sort();
        let d = Sha256::digest(lines.concat().as_bytes());
        hex(&d)
    }
}

/// Whether `data` looks binary: a NUL in its first [`BINARY_PROBE`] bytes.
pub fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_PROBE)].contains(&0)
}

/// A version-2 pack written one object at a time, each deflated.
pub struct PackWriter {
    out: Vec<u8>,
    count: u32,
    written: HashSet<Id>,
}

impl Default for PackWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl PackWriter {
    pub fn new() -> PackWriter {
        let mut out = b"PACK".to_vec();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        PackWriter {
            out,
            count: 0,
            written: HashSet::new(),
        }
    }

    /// Adds an object of `kind` (1 commit, 2 tree, 3 blob) holding `body`, once; its id.
    pub fn add(&mut self, kind: u8, body: &[u8]) -> Result<Id, String> {
        let id = id_of(kind, body)?;
        if !self.written.insert(id) {
            return Ok(id);
        }
        let mut size = body.len();
        let mut byte = (kind << 4) | (size & 0x0f) as u8;
        size >>= 4;
        while size > 0 {
            self.out.push(byte | 0x80);
            byte = (size & 0x7f) as u8;
            size >>= 7;
        }
        self.out.push(byte);
        self.out
            .extend_from_slice(&miniz_oxide::deflate::compress_to_vec_zlib(body, 6));
        self.count += 1;
        Ok(id)
    }

    /// How many objects it holds.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The pack, its count filled in and its SHA-1 trailer added.
    pub fn finish(mut self) -> Vec<u8> {
        self.out[8..12].copy_from_slice(&self.count.to_be_bytes());
        let digest = Sha1::digest(&self.out);
        self.out.extend_from_slice(&digest);
        self.out
    }
}

/// A version-2 git bundle of `pack`, a whole pack, with `tip` as `refname`: what `git clone`
/// and `git fetch` read back.
pub fn bundle(tip: &str, refname: &str, pack: &[u8]) -> Vec<u8> {
    let mut out = format!("# v2 git bundle\n{tip} {refname}\n\n").into_bytes();
    out.extend_from_slice(pack);
    out
}

/// What remained of the denied strings after the rewrite, by where: zero everywhere is the
/// proof the plan answers.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Residue {
    /// In text files.
    pub files: usize,
    /// In binary files, which are never rewritten.
    pub binary_files: usize,
    /// In file or directory names.
    pub names: usize,
    /// In commit messages.
    pub messages: usize,
}

impl Residue {
    pub fn total(&self) -> usize {
        self.files + self.binary_files + self.names + self.messages
    }
}

/// What [`rewrite`] made.
pub struct Outcome {
    pub old_tip: String,
    pub new_tip: String,
    /// Commits in the history, and how many of them changed.
    pub commits: usize,
    pub commits_rewritten: usize,
    pub trees_rewritten: usize,
    pub files_rewritten: usize,
    /// The tips' trees: equal when the current tree was already clean.
    pub old_tree: String,
    pub new_tree: String,
    /// The denied strings left in every rewritten commit's files, names and message.
    pub residue: Residue,
    /// The new objects only: the rest of the new history is objects the repository has.
    pub pack: Vec<u8>,
    pub pack_objects: u32,
    /// Each rewritten commit, old id to new.
    pub commit_map: Vec<(String, String)>,
}

/// The parents of a commit, from its header.
fn parents(data: &[u8]) -> Result<Vec<Id>, String> {
    let mut out = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"parent ".as_slice()) {
            out.push(parse_id(
                std::str::from_utf8(rest).map_err(|_| bad("a parent"))?,
            )?);
        }
    }
    Ok(out)
}

fn tree_of(data: &[u8]) -> Result<Id, String> {
    let id = crate::pack::commit_tree(data)?;
    parse_id(&id)
}

/// Git's order of tree entries: by name, a tree's name as if it ended in `/`.
fn tree_order(a: &(Vec<u8>, Vec<u8>, Id), b: &(Vec<u8>, Vec<u8>, Id)) -> std::cmp::Ordering {
    let key = |e: &(Vec<u8>, Vec<u8>, Id)| {
        let mut k = e.1.clone();
        if e.0 == b"40000" {
            k.push(b'/');
        }
        k
    };
    key(a).cmp(&key(b))
}

struct Rewriter<'s, 'a> {
    store: &'s mut Store<'a>,
    rules: &'s Rules,
    /// Old tree or blob id to new, for every one seen (equal when unchanged).
    seen: HashMap<Id, Id>,
    commits: HashMap<Id, Id>,
    writer: PackWriter,
    residue: Residue,
    trees_rewritten: usize,
    files_rewritten: usize,
}

impl Rewriter<'_, '_> {
    fn blob(&mut self, id: Id) -> Result<Id, String> {
        if let Some(n) = self.seen.get(&id) {
            return Ok(*n);
        }
        let (kind, data) = self.store.get_raw(&id)?;
        if kind != 3 {
            return Err(bad("a file entry is not a blob"));
        }
        let new = if is_binary(&data) {
            self.residue.binary_files += self.rules.hits(&data);
            id
        } else {
            match self.rules.apply(&data) {
                Some(out) => {
                    self.residue.files += self.rules.hits(&out);
                    self.files_rewritten += 1;
                    self.writer.add(3, &out)?
                }
                None => {
                    self.residue.files += self.rules.hits(&data);
                    id
                }
            }
        };
        self.seen.insert(id, new);
        Ok(new)
    }

    fn tree(&mut self, id: Id) -> Result<Id, String> {
        if let Some(n) = self.seen.get(&id) {
            return Ok(*n);
        }
        let (kind, data) = self.store.get_raw(&id)?;
        if kind != 2 {
            return Err(bad("a tree entry is not a tree"));
        }
        let mut entries: Vec<(Vec<u8>, Vec<u8>, Id)> = Vec::new();
        let mut rest: &[u8] = &data;
        while !rest.is_empty() {
            let sp = rest
                .iter()
                .position(|&b| b == b' ')
                .ok_or_else(|| bad("a tree entry has no mode"))?;
            let nul = rest
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| bad("a tree entry's name is unterminated"))?;
            if nul < sp || rest.len() < nul + 21 {
                return Err(bad("a tree entry is cut short"));
            }
            let mut eid = [0u8; 20];
            eid.copy_from_slice(&rest[nul + 1..nul + 21]);
            entries.push((rest[..sp].to_vec(), rest[sp + 1..nul].to_vec(), eid));
            rest = &rest[nul + 21..];
        }
        let mut changed = false;
        let mut renamed = false;
        for e in &mut entries {
            let new_id = match e.0.as_slice() {
                b"40000" => self.tree(e.2)?,
                // A submodule's commit is not in this history.
                b"160000" => e.2,
                _ => self.blob(e.2)?,
            };
            if new_id != e.2 {
                e.2 = new_id;
                changed = true;
            }
            if let Some(name) = self.rules.apply(&e.1) {
                if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
                    return Err("a placeholder would make a file name invalid".into());
                }
                e.1 = name;
                changed = true;
                renamed = true;
            }
            self.residue.names += self.rules.hits(&e.1);
        }
        let new = if changed {
            if renamed {
                entries.sort_by(tree_order);
                if entries.windows(2).any(|w| w[0].1 == w[1].1) {
                    return Err("a placeholder would give two files one name".into());
                }
            }
            let mut body = Vec::with_capacity(data.len());
            for (mode, name, eid) in &entries {
                body.extend_from_slice(mode);
                body.push(b' ');
                body.extend_from_slice(name);
                body.push(0);
                body.extend_from_slice(eid);
            }
            self.trees_rewritten += 1;
            self.writer.add(2, &body)?
        } else {
            id
        };
        self.seen.insert(id, new);
        Ok(new)
    }

    /// Commit `id` rewritten, its parents already done.
    fn commit(&mut self, id: Id) -> Result<Id, String> {
        let (kind, data) = self.store.get_raw(&id)?;
        if kind != 1 {
            return Err(bad("a parent is not a commit"));
        }
        let split = data
            .windows(2)
            .position(|w| w == b"\n\n")
            .map_or(data.len(), |p| p + 1);
        let (head, message) = data.split_at(split);
        let mut new_head: Vec<u8> = Vec::with_capacity(head.len());
        let mut signature = false;
        let mut lines: Vec<&[u8]> = head.split(|&b| b == b'\n').collect();
        if lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let mut in_signature = false;
        for line in lines {
            if in_signature && line.starts_with(b" ") {
                continue;
            }
            in_signature = false;
            if let Some(t) = line.strip_prefix(b"tree ".as_slice()) {
                let old = parse_id(std::str::from_utf8(t).map_err(|_| bad("a tree line"))?)?;
                let new = self.tree(old)?;
                new_head.extend_from_slice(format!("tree {}\n", hex(&new)).as_bytes());
            } else if let Some(p) = line.strip_prefix(b"parent ".as_slice()) {
                let old = parse_id(std::str::from_utf8(p).map_err(|_| bad("a parent line"))?)?;
                let new = *self
                    .commits
                    .get(&old)
                    .ok_or_else(|| bad("a parent was not rewritten first"))?;
                new_head.extend_from_slice(format!("parent {}\n", hex(&new)).as_bytes());
            } else if line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ") {
                // A signature no longer holds once anything changes: dropped then, below.
                signature = true;
                in_signature = true;
                continue;
            } else {
                new_head.extend_from_slice(line);
                new_head.push(b'\n');
            }
        }
        let new_message = self.rules.apply(message);
        let message: &[u8] = new_message.as_deref().unwrap_or(message);
        self.residue.messages += self.rules.hits(message);
        let mut body = new_head;
        body.extend_from_slice(message);
        if !signature && body == *data {
            return Ok(id);
        }
        if signature && new_message.is_none() {
            // Unchanged but for its signature? Then it is unchanged: keep it, signed.
            let mut unsigned = Vec::new();
            let mut skip = false;
            for line in head.split(|&b| b == b'\n') {
                if skip && line.starts_with(b" ") {
                    continue;
                }
                skip = line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ");
                if !skip {
                    unsigned.extend_from_slice(line);
                    unsigned.push(b'\n');
                }
            }
            unsigned.pop();
            unsigned.extend_from_slice(message);
            if unsigned == body {
                return Ok(id);
            }
        }
        self.writer.add(1, &body)
    }
}

/// The history of `tip` in `store` rewritten with `rules`: every commit's files (text files
/// only), file and directory names and message. Authors, committers, dates and the commit graph
/// are kept; a commit's signature is dropped when the commit changes. Objects nothing changed
/// keep their ids, so the new pack holds only the new objects.
pub fn rewrite(store: &mut Store<'_>, tip: &str, rules: &Rules) -> Result<Outcome, String> {
    let tip_id = parse_id(tip)?;
    // Every commit, parents before children.
    let mut order: Vec<Id> = Vec::new();
    let mut done: HashSet<Id> = HashSet::new();
    let mut stack: Vec<(Id, bool)> = vec![(tip_id, false)];
    while let Some((c, expanded)) = stack.pop() {
        if done.contains(&c) {
            continue;
        }
        if expanded {
            done.insert(c);
            order.push(c);
            continue;
        }
        let (kind, data) = store.get_raw(&c)?;
        if kind != 1 {
            return Err(format!("{} is not a commit", hex(&c)));
        }
        stack.push((c, true));
        for p in parents(&data)? {
            if !done.contains(&p) {
                stack.push((p, false));
            }
        }
    }
    let mut w = Rewriter {
        store,
        rules,
        seen: HashMap::new(),
        commits: HashMap::new(),
        writer: PackWriter::new(),
        residue: Residue::default(),
        trees_rewritten: 0,
        files_rewritten: 0,
    };
    let mut commit_map = Vec::new();
    for c in &order {
        let new = w.commit(*c)?;
        if new != *c {
            commit_map.push((hex(c), hex(&new)));
        }
        w.commits.insert(*c, new);
    }
    let new_tip = w.commits[&tip_id];
    let (_, old_data) = w.store.get_raw(&tip_id)?;
    let old_tree = tree_of(&old_data)?;
    let new_tree = w.seen.get(&old_tree).copied().unwrap_or(old_tree);
    let pack_objects = w.writer.count();
    Ok(Outcome {
        old_tip: tip.to_string(),
        new_tip: hex(&new_tip),
        commits: order.len(),
        commits_rewritten: commit_map.len(),
        trees_rewritten: w.trees_rewritten,
        files_rewritten: w.files_rewritten,
        old_tree: hex(&old_tree),
        new_tree: hex(&new_tree),
        residue: w.residue,
        pack: w.writer.finish(),
        pack_objects,
        commit_map,
    })
}
