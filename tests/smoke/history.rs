//! The history rewrite (docs/plans/history-rewrite.md): a fake repository whose history holds
//! made-up private strings in files, a file name and messages, rewritten with a replacement map;
//! the plan's proofs (no string left, the tree equal to main's), the apply's compare-and-swap
//! and refusals, and the delegation never-list.

use std::path::Path;

use pigeon_capabilities::history_rewrite as hr;
use pigeon_core::approval::{self, Kind};
use pigeon_core::approval_grant::{self as ag, Grant, IngestConstraints, Spec};
use pigeon_core::history::{self, Rules, Store};
use serde_json::json;

use super::{git, repo};

/// Made-up strings, standing in for the private ones; never real.
const MAP: [(&str, &str); 3] = [
    ("zebra-instance", "home-a"),
    ("Quill Fakename", "Person B"),
    (
        "feed0000000000000000000000000000",
        "00000000000000000000000000000001",
    ),
];

fn map() -> Vec<(String, String)> {
    MAP.iter()
        .map(|(f, t)| (f.to_string(), t.to_string()))
        .collect()
}

fn commit_as(dir: &Path, path: &str, body: &str, message: &str, who: &str) -> String {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(dir.join(parent)).unwrap();
    }
    std::fs::write(dir.join(path), body).unwrap();
    git(dir, &["add", "-A"], None);
    git(
        dir,
        &[
            "-c",
            &format!("user.name={who}"),
            "-c",
            &format!("user.email={}@example.com", who.to_lowercase()),
            "commit",
            "-q",
            "-m",
            message,
        ],
        None,
    );
    rev(dir, "HEAD")
}

fn rev(dir: &Path, what: &str) -> String {
    String::from_utf8(git(dir, &["rev-parse", what], None))
        .unwrap()
        .trim()
        .to_string()
}

/// The whole history of `tip`, as one pack: what a fetch of main with no haves answers.
fn whole(dir: &Path, tip: &str) -> Vec<u8> {
    git(
        dir,
        &["pack-objects", "--stdout", "--revs", "-q"],
        Some(&format!("{tip}\n")),
    )
}

/// `pack` stored in `dir`'s repository, as a push would.
fn store_pack(dir: &Path, pack: &[u8]) {
    let path = dir.join(".git/objects/pack/pack-rewritten.pack");
    std::fs::write(&path, pack).unwrap();
    git(dir, &["index-pack", path.to_str().unwrap()], None);
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8(out).unwrap()
}

#[test]
fn history_rewrite_removes_strings_keeps_authors_and_proves_the_tree() {
    let dir = repo("history-rewrite");
    commit_as(&dir, "README", "plain start\n", "Start", "Alice");
    commit_as(
        &dir,
        "docs/zebra-instance/notes.md",
        "instance zebra-instance, account feed0000000000000000000000000000\nowner Quill Fakename\n",
        "Notes for zebra-instance",
        "Bob",
    );
    // A binary file without any string stays as it is.
    std::fs::write(dir.join("logo.bin"), [0u8, 1, 2, 3, 0, 9]).unwrap();
    commit_as(
        &dir,
        "src/a.rs",
        "// Quill Fakename wrote this\n",
        "Add a.rs for Quill Fakename",
        "Alice",
    );
    let dirty = rev(&dir, "HEAD");
    // The scrub: main's tree no longer holds a string (as Package B lands it).
    git(&dir, &["mv", "docs/zebra-instance", "docs/home-a"], None);
    std::fs::write(
        dir.join("docs/home-a/notes.md"),
        "instance home-a, account 00000000000000000000000000000001\nowner Person B\n",
    )
    .unwrap();
    commit_as(
        &dir,
        "src/a.rs",
        "// Person B wrote this\n",
        "Scrub private strings",
        "Bob",
    );
    let tip = rev(&dir, "HEAD");
    let rules = Rules::new(&map(), &[]).unwrap();

    // The plan of main: every string gone, the tree main's own.
    let pack = whole(&dir, &tip);
    let mut store = Store::open(&pack, 4096).unwrap();
    assert_eq!(
        store.len(),
        text(git(&dir, &["rev-list", "--objects", &tip], None))
            .lines()
            .count()
    );
    let o = history::rewrite(&mut store, &tip, &rules).unwrap();
    assert_eq!(o.commits, 4);
    assert_eq!(
        o.commits_rewritten, 3,
        "the first commit holds no string, so it keeps its id"
    );
    assert_eq!(o.residue.total(), 0);
    assert_eq!(o.old_tree, o.new_tree, "the scrubbed tree is main's");
    assert_ne!(o.old_tip, o.new_tip);
    assert_eq!(hr::refusal(&o), None);

    // The new objects complete the history: git reads it, and no string is anywhere in it.
    store_pack(&dir, &o.pack);
    let new = &o.new_tip;
    assert_eq!(
        text(git(&dir, &["rev-list", "--count", new], None)).trim(),
        "4"
    );
    git(
        &dir,
        &["fsck", "--no-dangling", "--connectivity-only"],
        None,
    );
    let all = text(git(&dir, &["log", "-p", "--format=%B", new], None));
    for (real, placeholder) in MAP {
        assert!(!all.contains(real), "a string is left in the history");
        assert!(all.contains(placeholder));
    }
    let names = text(git(&dir, &["log", "--name-only", "--format=", new], None));
    assert!(names.contains("docs/home-a/notes.md") && !names.contains("zebra"));
    assert_eq!(
        text(git(
            &dir,
            &["log", "--format=%s", "-1", &format!("{new}~2")],
            None
        ))
        .trim(),
        "Notes for home-a"
    );
    // Authors, committers and dates are kept as they were.
    let who = |c: &str| {
        text(git(
            &dir,
            &["log", "--format=%an %ae %ad %cn %ce %cd", c],
            None,
        ))
    };
    assert_eq!(who(&tip), who(new));
    assert_eq!(
        rev(&dir, &format!("{new}^{{tree}}")),
        rev(&dir, &format!("{tip}^{{tree}}"))
    );
    assert_eq!(
        rev(&dir, &format!("{new}~3")),
        rev(&dir, &format!("{tip}~3"))
    );
    // The binary file is the same blob.
    assert_eq!(
        rev(&dir, &format!("{new}:logo.bin")),
        rev(&dir, &format!("{tip}:logo.bin"))
    );
    // The same map rewrites to the same history: the plan is reproducible.
    let mut again = Store::open(&pack, history::CACHE_BYTES).unwrap();
    assert_eq!(
        history::rewrite(&mut again, &tip, &rules).unwrap().new_tip,
        *new
    );

    // Planned before the scrub: the tree differs from main's, so the plan refuses.
    let early = whole(&dir, &dirty);
    let mut store = Store::open(&early, history::CACHE_BYTES).unwrap();
    let o = history::rewrite(&mut store, &dirty, &rules).unwrap();
    assert_ne!(o.old_tree, o.new_tree);
    assert!(hr::refusal(&o).unwrap().contains("must be scrubbed"));

    // A map that misses a string (or its case) leaves residue: refused, counted, never shown.
    let short = Rules::new(&map()[..2], &["FEED0000000000000000000000000000".into()]).unwrap();
    let mut store = Store::open(&pack, history::CACHE_BYTES).unwrap();
    let o = history::rewrite(&mut store, &tip, &short).unwrap();
    assert!(o.residue.files > 0);
    let why = hr::refusal(&o).unwrap();
    assert!(why.contains("remain") && !why.to_lowercase().contains("feed0000"));

    // What the owner approves names commits and digests, never a string.
    let payload = hr::payload("ns/repo", "main", &o, &Rules::digest(&map()), "k", "s");
    let shown = format!("{payload} {:?}", hr::summary_lines(&payload));
    for (real, _) in MAP {
        assert!(!shown.contains(real));
    }
    assert_eq!(Rules::digest(&map()), {
        let mut m = map();
        m.reverse();
        Rules::digest(&m)
    });
    assert_eq!(
        hr::digest("ns/repo", &payload),
        hr::digest("ns/repo", &payload)
    );

    // A malformed pack is refused.
    let mut cut = pack.clone();
    let n = cut.len();
    cut[n - 1] ^= 1;
    assert!(Store::open(&cut, 4096).is_err());

    // The platform's runtime deny-list counts too, matched as the public repo's boundary
    // matches it: a term the map misses is residue, so the plan refuses.
    let platform = |terms: &[&str]| pigeon_core::privacy::Rules::new(terms.iter().copied());
    let with = Rules::new(&map(), &[])
        .unwrap()
        .with_privacy(&map(), platform(&["bob@example.com", "alicecorp"]))
        .unwrap();
    assert_eq!(
        with.privacy_terms(),
        1,
        "an example address is exempt from the deny-list"
    );
    let only_map = Rules::new(&map(), &[]).unwrap();
    assert_eq!(only_map.hits(b"made by AliceCorp"), 0);
    assert_eq!(with.hits(b"made by AliceCorp"), 1);
    assert_eq!(with.hits(b"alicecorporate"), 0, "on word boundaries only");
    let mut store = Store::open(&pack, history::CACHE_BYTES).unwrap();
    let clean = history::rewrite(&mut store, &tip, &with).unwrap();
    assert_eq!(
        clean.residue.total(),
        0,
        "the history holds no platform term"
    );
    // A placeholder holding a platform term could never come clean.
    let bad_map = vec![("zebra-instance".to_string(), "alicecorp".to_string())];
    assert!(
        Rules::new(&bad_map, &[])
            .unwrap()
            .with_privacy(&bad_map, platform(&["alicecorp"]))
            .unwrap_err()
            .contains("deny-list")
    );
    // A history holding a platform term the map does not replace is refused.
    std::fs::write(dir.join("README"), "made by AliceCorp\n").unwrap();
    git(&dir, &["add", "-A"], None);
    git(&dir, &["commit", "-q", "-m", "Credit"], None);
    let later = rev(&dir, "HEAD");
    let later_pack = whole(&dir, &later);
    let mut store = Store::open(&later_pack, history::CACHE_BYTES).unwrap();
    let o = history::rewrite(&mut store, &later, &with).unwrap();
    assert!(o.residue.files > 0);
    assert!(hr::refusal(&o).unwrap().contains("remain"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_rewrite_rules_and_apply_refusals() {
    // A placeholder holding a denied string could never come clean.
    assert!(
        Rules::new(&[("zebra".into(), "zebra-2".into())], &[])
            .unwrap_err()
            .contains("denied")
    );
    assert!(Rules::new(&[], &[]).is_err());
    assert!(Rules::new(&[("a".into(), "b".into()), ("a".into(), "c".into())], &[]).is_err());
    let rules = Rules::new(&map(), &[]).unwrap();
    // Longest first, left to right.
    let long = Rules::new(
        &[
            ("zebra".into(), "x".into()),
            ("zebra-instance".into(), "home-a".into()),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(
        long.apply(b"a zebra-instance, a zebra").unwrap(),
        b"a home-a, a x"
    );
    assert_eq!(rules.apply(b"nothing here"), None);
    assert_eq!(rules.hits(b"ZEBRA-INSTANCE and zebra-instance"), 2);
    assert_eq!(
        hr::parse_map(&json!([["a", "b"]])).unwrap(),
        vec![("a".into(), "b".into())]
    );
    assert!(hr::parse_map(&json!([["a"]])).is_err());

    // Compare-and-swap: main must still be the planned old tip, or (resuming) the new one.
    assert_eq!(hr::main_against(Some("o"), "o", "n"), hr::Main::Old);
    assert_eq!(hr::main_against(Some("n"), "o", "n"), hr::Main::New);
    assert_eq!(hr::main_against(Some("x"), "o", "n"), hr::Main::Moved);
    assert_eq!(hr::main_against(None, "o", "n"), hr::Main::Moved);
    let u = hr::cas("main", "o", "n");
    assert_eq!(
        (u.name.as_str(), u.old.as_str(), u.new.as_str()),
        ("refs/heads/main", "o", "n")
    );
    // A remote that moved main meanwhile refuses the update: git's own CAS, on a real repo.
    let dir = repo("history-rewrite-cas");
    let a = super::commit(&dir, "one");
    let b = super::commit(&dir, "two");
    let moved = std::process::Command::new("git")
        .args(["update-ref", "refs/heads/main", &a, &a])
        .current_dir(&dir)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!moved.success(), "main is {b}, not the old tip named");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        hr::updated(&["ok refs/heads/main".into()], "refs/heads/main"),
        Ok(())
    );
    let ng = hr::updated(&["ng refs/heads/main stale info".into()], "refs/heads/main");
    assert_eq!(ng, Err("stale info".into()));
    let gh = hr::github_refusal("protected branch hook declined");
    assert!(gh.contains("protected branch hook declined") && gh.contains("ruleset"));
    let refs = [
        ("refs/heads/main", "m"),
        ("refs/heads/claude/x", "c"),
        ("refs/heads/codex/y", "d"),
        ("refs/heads/other", "e"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    let deletes = hr::stale_deletes(&refs);
    assert_eq!(deletes.len(), 2);
    assert!(deletes.iter().all(|d| d.new == pigeon_core::git::ZERO));

    // The backup's 30-day rule, kept beside the bucket's other rules.
    let rules = json!([{ "id": "other", "enabled": true }]);
    let set = pigeon_core::r2::with_expiry_rule(&rules, hr::RULE, hr::PREFIX, hr::MAX_AGE_SECS);
    assert_eq!(set["rules"].as_array().unwrap().len(), 2);
    assert!(pigeon_core::r2::has_expiry_rule(
        &set["rules"],
        hr::RULE,
        hr::PREFIX,
        30 * 24 * 3600
    ));
    let bundle = history::bundle("o", "refs/heads/main", b"PACK");
    assert!(bundle.starts_with(b"# v2 git bundle\no refs/heads/main\n\n"));
}

#[test]
fn history_rewrite_is_never_delegated() {
    for tool in [history::PLAN_TOOL, history::APPLY_TOOL] {
        assert!(ag::never(tool), "{tool}");
    }
    assert!(ag::never_kind(history::KIND));
    let t0 = 1_000_000;
    let spec = |tool: &str| Spec {
        tool: tool.into(),
        instance: "home-a".into(),
        grantee_id: "agent".into(),
        constraints: IngestConstraints {
            connection: "example-connection".into(),
            keys: vec!["k".into()],
            dry_run: true,
            keep_archives: true,
            reopen_kept_archives: None,
            max_live_bytes: 1,
            max_usd: 1.0,
            max_minutes: None,
            allow_continuation: false,
            archive_inflated_gib: None,
            archive_member_gib: None,
            skip_over: None,
            scratch_gib: None,
        },
        expires_ms: t0 + 1000,
        uses: 1,
    };
    for tool in [history::PLAN_TOOL, history::APPLY_TOOL] {
        assert!(
            ag::validate_spec(&spec(tool), t0)
                .unwrap_err()
                .contains("never delegated")
        );
    }
    // A grant for an allowed tool still cannot approve a history rewrite.
    let grant = Grant {
        id: "grant1".into(),
        person_id: "owner".into(),
        grantee_id: "agent".into(),
        grantee_name: "Agent".into(),
        spec: spec("data_ingest_plan"),
        uses_left: 1,
        created_ms: t0,
        revoked_ms: None,
        revoked_by: None,
        used: vec![],
    };
    let kind = Kind::Other(history::KIND.into());
    let payload = json!({ "old_tip": "o", "new_tip": "n" });
    let target = approval::new(
        "plan1".into(),
        kind.clone(),
        "ns/repo".into(),
        approval::payload_digest(&kind, "ns/repo", &payload),
        json!({}),
        payload,
        "agent".into(),
        Some("owner".into()),
        t0 + 1,
    );
    let refused =
        pigeon_capabilities::grants::delegation_refusal(&target, &grant, "agent", t0 + 2, |_| {
            Ok(Default::default())
        });
    assert!(refused.unwrap_err().contains("never delegated"));
    // Only the approver named, the owner, may approve it.
    let mut r = target.clone();
    let d = r.digest.clone();
    assert!(approval::decide(&mut r, true, &d, "someone-else", t0 + 3).is_err());
    assert!(approval::decide(&mut r, true, &d, "owner", t0 + 3).is_ok());
}
