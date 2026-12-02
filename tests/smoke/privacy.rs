//! The public repo's boundary (AGENTS.md › Public repo): the privacy scan that `branch_push`,
//! the Lander and `privacy_check` run. Every identifier here is made up.

use super::*;

use pigeon_core::privacy::{self, Kind, Rules};

/// A made-up 32-hex account id, built at run time so this file holds none.
fn fake_account() -> String {
    "5e3f9a7c".repeat(4).chars().rev().collect::<String>()[..31].to_string() + "b"
}

/// A made-up personal address, built at run time.
fn fake_email() -> String {
    format!("{}@{}", "ottoline", "zebra-mail.net")
}

fn fake_rules() -> Rules {
    Rules::new([
        "zebra-instance".to_string(),
        "Ottoline Quarrybrook".to_string(),
        "Ottoline".to_string(),
        "zebra-vault-bucket".to_string(),
        fake_account(),
    ])
}

/// Each finding serialized: what an answer or a refusal shows.
fn shown(findings: &[privacy::Finding]) -> String {
    serde_json::to_string(findings).unwrap()
}

/// The pure scan: the deny-list on word-ish boundaries and case-insensitive, the generic
/// patterns, placeholders and exemptions, and findings that never carry the matched text.
#[test]
fn privacy_scan_lines_and_diffs() {
    let rules = fake_rules();
    assert_eq!(rules.len(), 5);
    // Platform names, generic words and short strings never become terms.
    assert!(Rules::new(["pigeon", "pigeon.dev", "proxy.pigeon.dev", "blog", "ab"]).is_empty());
    assert!(Rules::new(["tenant.pigeon.dev", "pigeon-sites", "example-source-bucket"]).is_empty());

    // A hit: the file and line are named, the kind given, the text never.
    let text = "# Notes\n\nThe ZEBRA-INSTANCE site moved.\nnothing here\n";
    let found = privacy::scan_text("docs/notes.md", text, &rules);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file, "docs/notes.md");
    assert_eq!(found[0].line, 3);
    assert_eq!(found[0].kind, Kind::DenyList);
    assert!(!shown(&found).to_lowercase().contains("zebra-instance"));
    let summary = privacy::summary(&found, 10);
    assert_eq!(summary, "docs/notes.md:3 (deny-list)");

    // Word-ish boundaries: `-`, `.`, `/` and `_` bound a term; letters and digits do not.
    for hit in [
        "zebra-instance.example.test",
        "s3://zebra-vault-bucket/x",
        "id_zebra-instance_2",
        "Dear Ottoline,",
    ] {
        assert_eq!(
            privacy::scan_line(hit, &rules),
            vec![Kind::DenyList],
            "{hit}"
        );
    }
    for miss in ["zebra-instances", "xzebra-instance", "Ottolines"] {
        assert!(privacy::scan_line(miss, &rules).is_empty(), "{miss}");
    }

    // A GitHub user or repository named like a term is public in that sense: exempt inside a
    // github.com URL, not elsewhere.
    assert!(
        privacy::scan_line("https://github.com/zebra-instance/zebra-instance", &rules).is_empty()
    );
    assert!(privacy::scan_line("see github.com/zebra-instance", &rules).is_empty());
    assert_eq!(
        privacy::scan_line("zebra-instance/zebra-instance", &rules),
        vec![Kind::DenyList]
    );

    // Generic patterns, with no deny-list at all.
    let none = Rules::default();
    let account = fake_account();
    assert_eq!(
        privacy::scan_line(&format!("account_id = \"{account}\""), &none),
        vec![Kind::HexId]
    );
    assert_eq!(
        privacy::scan_line(&format!("write to {}", fake_email()), &none),
        vec![Kind::Email]
    );
    assert_eq!(
        privacy::scan_line("prefix: 07-ann/exports/takeout-ann-lee-2025-01-01/", &none),
        vec![Kind::PersonalPath]
    );
    assert_eq!(
        privacy::scan_line("cd /Users/ottoline/Documents/x", &none),
        vec![Kind::PersonalPath]
    );

    // A Claude session id in prose is a finding; the trailer commits carry is not.
    let session = format!("session_{}", "Ab1".repeat(8));
    assert_eq!(
        privacy::scan_line(&format!("see {session} for the run"), &none),
        vec![Kind::SessionId]
    );
    assert!(
        privacy::scan_line(
            &format!("Claude-Session: https://claude.ai/code/{session}"),
            &none
        )
        .is_empty()
    );
    // Long numeric ids (a GitHub App's) can be terms; short numbers never are.
    assert_eq!(Rules::new(["4815162342", "2025"]).len(), 1);

    // Placeholders and the bots' identities pass, as do git ids and longer hashes.
    for ok in [
        "tenant-a, home-a and incumbent-a; Person B; the owner",
        "user@example.test and ops@mail.example.test",
        "account_id = \"00000000000000000000000000000001\"",
        "account_id = \"00000000000000000000000000000002\"",
        "<account-id>",
        "\"deadbeefdeadbeefdeadbeefdeadbeef\"",
        "example-source-bucket, example-backup-bucket, do-example-import, b2-example",
        "example/takeout-2025-12-29/",
        "Co-Authored-By: Claude <noreply@anthropic.com>",
        "Codex <codex@openai.com>, pigeon <land@pigeon.dev>",
        "1234+someone@users.noreply.github.com",
        "commit 5debb12b0a9e4b3c2d1e0f9a8b7c6d5e4f3a2b1c",
        "sha256 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "cd /home/runner/work && ls /Users/you/",
        "https://platform.pigeon.dev/mcp and proxy.pigeon.dev",
    ] {
        assert!(privacy::scan_line(ok, &rules).is_empty(), "{ok}");
    }

    // A unified diff: only added lines, by the new file's line numbers; a removed line is
    // never a finding; a new file's path is scanned too.
    let diff = "diff --git a/docs/a.md b/docs/a.md\n\
                --- a/docs/a.md\n\
                +++ b/docs/a.md\n\
                @@ -1,3 +1,4 @@\n \
                one\n\
                -the zebra-instance line goes\n\
                +the tenant-a line comes\n \
                three\n\
                +and Ottoline Quarrybrook arrives\n\
                diff --git a/zebra-vault-bucket.txt b/zebra-vault-bucket.txt\n\
                new file mode 100644\n\
                --- /dev/null\n\
                +++ b/zebra-vault-bucket.txt\n\
                @@ -0,0 +1 @@\n\
                +clean\n";
    let found = privacy::scan_diff(diff, &rules);
    let at: Vec<(String, usize, Kind)> = found
        .iter()
        .map(|f| (f.file.clone(), f.line, f.kind))
        .collect();
    assert_eq!(
        at,
        vec![
            ("docs/a.md".to_string(), 4, Kind::DenyList),
            ("zebra-vault-bucket.txt".to_string(), 0, Kind::DenyList),
        ]
    );
    assert!(!shown(&found).contains("Ottoline"));

    // Moving a line within a file is not adding it.
    assert!(
        privacy::added_lines(Some("a\nzebra-instance\nb\n"), "zebra-instance\na\nb\n").is_empty()
    );
}

/// A git bundle as `branch_push` gets it, with a thin pack resolved against its base, scanned
/// commit by commit: a hit is refused by file and line, the message too, the author exempt.
#[test]
fn privacy_scan_of_a_bundle() {
    use pigeon_core::{bundle, pack};

    let dir = repo("privacy");
    // Main: a long file, so the branch's change to it is a delta on main's blob (a thin pack).
    let long: String = (1..=60)
        .map(|i| format!("line {i} of the guide\n"))
        .collect();
    std::fs::write(dir.join("guide.md"), &long).unwrap();
    git(&dir, &["add", "guide.md"], None);
    git(&dir, &["commit", "-q", "-m", "a guide"], None);
    let main = String::from_utf8(git(&dir, &["rev-parse", "HEAD"], None))
        .unwrap()
        .trim()
        .to_string();

    // The branch: authored by a person whose name is on the deny-list (authorship is exempt),
    // with a trailer naming them, and a body line that names them (not exempt).
    git(&dir, &["checkout", "-q", "-b", "work"], None);
    let changed = long.replace(
        "line 30 of the guide\n",
        "line 30 of the guide\nthe zebra-instance bucket\n",
    );
    std::fs::write(dir.join("guide.md"), changed).unwrap();
    std::fs::write(
        dir.join("clean.md"),
        "tenant-a uses example-source-bucket\n",
    )
    .unwrap();
    git(&dir, &["add", "guide.md", "clean.md"], None);
    let author = format!("Ottoline Quarrybrook <{}>", fake_email());
    let message = format!(
        "Describe the guide\n\nAsked for by Ottoline.\n\nCo-Authored-By: {author}\n\
         Co-Authored-By: Claude <noreply@anthropic.com>\n"
    );
    git(
        &dir,
        &["commit", "-q", "--author", &author, "-F", "-"],
        Some(&message),
    );
    let tip = String::from_utf8(git(&dir, &["rev-parse", "HEAD"], None))
        .unwrap()
        .trim()
        .to_string();

    // What Artifacts holds (main, whole) and the bundle `git bundle create main..work` makes.
    let whole_main = || {
        pack::objects(&git(
            &dir,
            &["pack-objects", "--stdout", "--revs", "-q"],
            Some("main\n"),
        ))
        .unwrap()
    };
    let base = whole_main();
    let file = dir.join("work.bundle");
    git(
        &dir,
        &[
            "bundle",
            "create",
            "-q",
            file.to_str().unwrap(),
            "main..work",
        ],
        None,
    );
    let data = std::fs::read(&file).unwrap();
    let parsed = bundle::parse(&data).unwrap();
    assert_eq!(parsed.prerequisites, vec![main.clone()]);
    // Without the base the thin delta stays unresolved; with it, it resolves.
    let mut objects = pack::objects_with(parsed.pack, &base).unwrap();
    assert_eq!(objects.unresolved, 0);
    objects.by_id.extend(base.by_id);

    let rules = fake_rules();
    let report =
        pigeon_capabilities::privacy::scan_objects(&objects, &parsed.prerequisites, &tip, &rules)
            .unwrap();
    assert_eq!(report.commits, 1);
    let at: Vec<(String, usize, Kind)> = report
        .findings
        .iter()
        .map(|f| (f.file.clone(), f.line, f.kind))
        .collect();
    assert_eq!(
        at,
        vec![
            (format!("commit {tip} message"), 3, Kind::DenyList),
            ("guide.md".to_string(), 31, Kind::DenyList),
        ],
        "{:?}",
        report.skipped
    );
    // The refusal names file:line, never the text, the name or the address.
    let why = pigeon_capabilities::privacy::refusal(&report).unwrap();
    assert!(why.contains("guide.md:31 (deny-list)"), "{why}");
    let answer = pigeon_capabilities::privacy::answer(&report, &rules, &tip).to_string();
    for text in [&why, &answer] {
        let lower = text.to_lowercase();
        assert!(!lower.contains("zebra-instance"));
        assert!(!lower.contains("ottoline"));
        assert!(!lower.contains("zebra-mail"));
    }
    assert_eq!(
        pigeon_capabilities::privacy::answer(&report, &rules, &tip)["deny_terms"],
        5
    );

    // A clean follow-up on top: nothing found, so it would be written.
    git(&dir, &["checkout", "-q", "-b", "clean", &main], None);
    std::fs::write(
        dir.join("clean.md"),
        "Person B, home-a, user@example.test\n",
    )
    .unwrap();
    git(&dir, &["add", "clean.md"], None);
    git(&dir, &["commit", "-q", "-m", "Placeholders only"], None);
    let clean_tip = String::from_utf8(git(&dir, &["rev-parse", "HEAD"], None))
        .unwrap()
        .trim()
        .to_string();
    let more = pack(&dir, &clean_tip, &main);
    let mut objects = pack::objects(&more).unwrap();
    objects.by_id.extend(whole_main().by_id);
    let report = pigeon_capabilities::privacy::scan_objects(
        &objects,
        std::slice::from_ref(&main),
        &clean_tip,
        &rules,
    )
    .unwrap();
    assert!(report.clean(), "{:?}", report.findings);
    assert!(pigeon_capabilities::privacy::refusal(&report).is_none());
}

/// The deny-list is derived from what the platform holds: an instance record's identifying
/// values and people's names, platform names left out.
#[test]
fn privacy_deny_list_from_records() {
    use pigeon_capabilities::privacy::{people_terms, record_terms, rules_from};

    let account = fake_account();
    let project = format!(
        "{}-{}-{}-{}-{}",
        "a1b2c3d4", "e5f6", "a7b8", "c9d0", "e1f2a3b4c5d6"
    );
    let record = json!({
        "id": "zebra-instance",
        "title": "A blog",
        "account": { "kind": "linked", "account_id": account },
        "zones": ["zebra-domain.net", "pigeon.dev"],
        "worker": "zebra-instance",
        "sites": [{ "name": "blog", "bucket": "zebra-vault-bucket" }],
        "data": { "ingest": { "connections": [
            { "id": "zebra-import", "provider": "digitalocean", "region": "fra1", "bucket": "zebra-cold-store" },
            { "id": "zebra-scw", "provider": "scaleway", "project_id": project }
        ] }, "email": { "address": fake_email() } }
    });
    let terms = record_terms(&record);
    for t in [
        "zebra-instance",
        "zebra-domain.net",
        "zebra-vault-bucket",
        "zebra-import",
        "zebra-cold-store",
    ] {
        assert!(terms.iter().any(|x| x == t), "{t}");
    }
    assert!(terms.contains(&account));
    assert!(terms.contains(&project));
    assert!(terms.contains(&fake_email()));
    // Generic values (a provider, a region, a site name) are not terms.
    assert!(!terms.iter().any(|x| x == "digitalocean" || x == "fra1"));
    assert_eq!(
        people_terms(&["Ottoline Quarrybrook".into()]),
        vec!["Ottoline Quarrybrook", "Ottoline", "Quarrybrook"]
    );

    let rules = rules_from(&[record], &["Ottoline Quarrybrook".into()], &[]);
    for line in [
        "served on blog.zebra-domain.net",
        "rclone copy zebra-cold-store:",
        "hello Quarrybrook",
    ] {
        assert_eq!(
            privacy::scan_line(line, &rules),
            vec![Kind::DenyList],
            "{line}"
        );
    }
    // The platform's own zone and the site's generic name are never denied.
    assert!(privacy::scan_line("https://pigeon.dev/blog", &rules).is_empty());
}
