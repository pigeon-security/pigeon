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

/// The owner's private lists (docs/plans/privacy-lists.md) and the platform's own vocabulary:
/// a generic word in a record's name is dropped, an exempt word passes, a whole record
/// identifier is never exempt, and an extra term is denied like a record's own.
#[test]
fn privacy_lists_exempt_extra_terms_and_vocabulary() {
    use pigeon_capabilities::privacy::{sources_from, vocabulary};
    use pigeon_core::privacy::{List, Lists, Vocabulary, add_refusal};

    // The platform's vocabulary comes from the Workers map at run time: a container class and
    // a template a record may name, read from the code, never written here.
    let map = pigeon_core::lanes::parse(include_str!("../../ci/workers.toml")).unwrap();
    let container = map
        .workers
        .iter()
        .flat_map(|w| w.containers.iter())
        .next()
        .expect("a Worker with a container class")
        .clone();
    let template = pigeon_capabilities::instances::record::HOME_TEMPLATES[1].to_string();
    let vocab = vocabulary();
    assert!(!vocab.is_empty());
    assert!(vocab.is_id(&container.to_ascii_lowercase()));
    assert!(vocab.is_id(&template));
    assert!(vocab.covers(&container.to_ascii_lowercase()));
    assert!(!vocab.covers("quarrybrook"));

    // A person whose display name holds that platform word, and a record naming the template.
    let person = format!("Ottoline {container}");
    let record = json!({
        "id": "zebra-instance",
        "account": { "kind": "linked", "account_id": fake_account() },
        "zones": ["zebra-domain.net"],
        "worker": format!("{}-{}", "zebra", "instance"),
        "sites": [{ "name": "home", "bucket": "zebra-vault-bucket", "template": template }],
    });
    let sources = sources_from(
        std::slice::from_ref(&record),
        &[person.clone(), "Quill Quarrybrook".into()],
        &[],
    );
    let plain = Rules::derive(&sources, &vocab, &Lists::default());
    // The generic word and the template are not terms; the person's own words still are.
    for ok in [
        format!("the {container} runs"),
        format!("site template {template}"),
    ] {
        assert!(privacy::scan_line(&ok, &plain).is_empty(), "{ok}");
    }
    for hit in [
        person.as_str(),
        "Ottoline",
        "hello Quarrybrook",
        "zebra-instance",
    ] {
        assert_eq!(
            privacy::scan_line(hit, &plain),
            vec![Kind::DenyList],
            "{hit}"
        );
    }
    // Without the vocabulary, the platform word would be denied.
    let bare = Rules::derive(&sources, &Vocabulary::default(), &Lists::default());
    assert_eq!(
        privacy::scan_line(&format!("the {container} runs"), &bare),
        vec![Kind::DenyList]
    );

    // An exempt word passes where it is only a word of a name.
    let exempt = Lists::new(["Quarrybrook".to_string()], Vec::<String>::new());
    assert!(add_refusal(List::Exempt, "Quarrybrook", &sources).is_none());
    let rules = Rules::derive(&sources, &vocab, &exempt);
    assert!(privacy::scan_line("hello Quarrybrook", &rules).is_empty());
    assert_eq!(
        privacy::scan_line("Quill Quarrybrook", &rules),
        vec![Kind::DenyList],
        "the full name stays denied"
    );
    // A whole record identifier is never exempt: refused when proposed, and kept if listed.
    for whole in [
        "zebra-instance",
        "Quill Quarrybrook",
        "zebra-vault-bucket",
        "zebra-domain.net",
    ] {
        let why = add_refusal(List::Exempt, whole, &sources).expect(whole);
        assert!(why.contains("whole record identifier"));
        assert!(!why.to_lowercase().contains(&whole.to_lowercase()));
    }
    assert!(add_refusal(List::Exempt, &fake_account(), &sources).is_some());
    let sneaky = Lists::new(
        [
            "zebra-instance".to_string(),
            "zebra-vault-bucket".to_string(),
        ],
        Vec::<String>::new(),
    );
    let rules = Rules::derive(&sources, &vocab, &sneaky);
    assert_eq!(
        privacy::scan_line("s3://zebra-vault-bucket and zebra-instance", &rules),
        vec![Kind::DenyList]
    );
    assert_eq!(rules.len(), plain.len());

    // An extra term, held by no record, is denied like a record's own: on word boundaries,
    // ignoring case.
    let extra_term = format!("{} {}", "Wendeline", "Ashgrove");
    let alias = "marrowquill".to_string();
    assert!(add_refusal(List::Terms, &extra_term, &sources).is_none());
    assert!(add_refusal(List::Terms, "ab", &sources).is_some());
    assert!(add_refusal(List::Terms, "pigeon", &sources).is_some());
    assert!(add_refusal(List::Terms, "pigeon-sites", &sources).is_some());
    let extra = Lists::new(Vec::<String>::new(), [extra_term.clone(), alias.clone()]);
    let rules = Rules::derive(&sources, &vocab, &extra);
    assert_eq!(rules.len(), plain.len() + 2);
    for hit in [
        "Signed, WENDELINE ASHGROVE".to_string(),
        format!("prefix: exports/{alias}-2025/"),
    ] {
        assert_eq!(
            privacy::scan_line(&hit, &rules),
            vec![Kind::DenyList],
            "{hit}"
        );
        assert!(privacy::scan_line(&hit, &plain).is_empty(), "{hit}");
    }
    assert!(privacy::scan_line("marrowquills", &rules).is_empty());
    // A diff that adds it is refused by file and line, never by the term.
    let diff = format!(
        "diff --git a/docs/a.md b/docs/a.md\n--- a/docs/a.md\n+++ b/docs/a.md\n\
         @@ -1,1 +1,2 @@\n one\n+thanks to {extra_term}\n"
    );
    let found = privacy::scan_diff(&diff, &rules);
    assert_eq!(privacy::summary(&found, 5), "docs/a.md:2 (deny-list)");
    assert!(!shown(&found).to_lowercase().contains("ashgrove"));
}

/// An extra term is caught in what `branch_push` and the Lander scan (a bundle's commits) and
/// in the history rewrite's proof.
#[test]
fn privacy_extra_terms_in_bundles_and_history() {
    use pigeon_core::history;
    use pigeon_core::privacy::{Lists, Sources, Vocabulary};

    let alias = format!("{}{}", "marrow", "quill");
    let rules = Rules::derive(
        &Sources::default(),
        &Vocabulary::default(),
        &Lists::new(Vec::<String>::new(), [alias.clone()]),
    );
    let dir = repo("privacy-extra");
    std::fs::write(dir.join("a.md"), "start\n").unwrap();
    git(&dir, &["add", "a.md"], None);
    git(&dir, &["commit", "-q", "-m", "start"], None);
    let rev = |what: &str| {
        String::from_utf8(git(&dir, &["rev-parse", what], None))
            .unwrap()
            .trim()
            .to_string()
    };
    let main = rev("HEAD");
    std::fs::write(dir.join("a.md"), format!("start\nkept at {alias}/notes\n")).unwrap();
    git(&dir, &["add", "a.md"], None);
    git(&dir, &["commit", "-q", "-m", "Notes"], None);
    let tip = rev("HEAD");
    let whole = |at: &str| {
        git(
            &dir,
            &["pack-objects", "--stdout", "--revs", "-q"],
            Some(&format!("{at}\n")),
        )
    };
    let mut objects = pigeon_core::pack::objects(&pack(&dir, &tip, &main)).unwrap();
    objects
        .by_id
        .extend(pigeon_core::pack::objects(&whole(&main)).unwrap().by_id);
    let report = pigeon_capabilities::privacy::scan_objects(
        &objects,
        std::slice::from_ref(&main),
        &tip,
        &rules,
    )
    .unwrap();
    let why = pigeon_capabilities::privacy::refusal(&report).unwrap();
    assert!(why.contains("a.md:2 (deny-list)"), "{why}");
    assert!(!why.contains(&alias));

    // The history rewrite's proof counts it: a map that does not replace it leaves residue.
    let map = vec![("zebra-instance".to_string(), "home-a".to_string())];
    let with = history::Rules::new(&map, &[])
        .unwrap()
        .with_privacy(&map, rules.clone())
        .unwrap();
    assert_eq!(with.privacy_terms(), 1);
    let all = whole(&tip);
    let mut store = history::Store::open(&all, history::CACHE_BYTES).unwrap();
    let o = history::rewrite(&mut store, &tip, &with).unwrap();
    assert!(o.residue.files > 0);
    assert!(
        pigeon_capabilities::history_rewrite::refusal(&o)
            .unwrap()
            .contains("remain")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The lists' approvals and answers never show a term, and are never delegated.
#[test]
fn privacy_lists_approvals_never_echo_or_delegate() {
    use pigeon_capabilities::privacy_lists as pl;
    use pigeon_core::approval::{self, Kind as ApprovalKind};
    use pigeon_core::approval_grant::{self as ag, Grant, IngestConstraints, Spec};
    use pigeon_core::privacy::{
        APPLY_TOOL, EXEMPT_TOOL, LIST_KIND, List, STATUS_TOOL, TERMS_TOOL, term_digest,
    };

    let term = format!("{} {}", "Wendeline", "Ashgrove");
    let sha = term_digest(&term);
    assert_eq!(sha, term_digest("  wendeline ashgrove "));
    for (list, remove) in [(List::Terms, false), (List::Exempt, true)] {
        let payload = pl::payload(list, remove, &sha, term.chars().count());
        let lines = pl::summary_lines(&payload).join("\n");
        let all = format!("{payload}\n{lines}").to_lowercase();
        assert!(
            !all.contains("wendeline") && !all.contains("ashgrove"),
            "{all}"
        );
        assert!(lines.contains(&sha[..pl::SHOWN_HEX]), "{lines}");
        assert!(lines.contains(&format!("{} characters", term.chars().count())));
        assert!(lines.contains(list.as_str()), "{lines}");
    }
    let status = pl::status_answer(
        &["quarrybrook".into()],
        std::slice::from_ref(&term),
        7,
        3,
        true,
    );
    let shown_status = status.to_string().to_lowercase();
    assert!(!shown_status.contains("quarrybrook") && !shown_status.contains("ashgrove"));
    assert_eq!(status["terms"]["entries"], 1);
    assert_eq!(
        status["exempt"]["sha256"][0].as_str().unwrap().len(),
        pl::SHOWN_HEX
    );
    assert!(
        pl::status_answer(&[], &[], 0, 0, false)["exempt"]
            .get("sha256")
            .is_none()
    );
    let entries = vec!["quarrybrook".to_string(), term.to_lowercase()];
    assert_eq!(pl::matching(&entries, &sha[..8]), vec![&entries[1]]);

    // Never delegated: neither the tools nor the kind.
    for tool in [EXEMPT_TOOL, TERMS_TOOL, APPLY_TOOL] {
        assert!(ag::never(tool), "{tool}");
    }
    assert!(!ag::never(STATUS_TOOL));
    assert!(ag::never_kind(LIST_KIND));
    let t0 = 1_000_000;
    let grant = Grant {
        id: "grant1".into(),
        person_id: "owner".into(),
        grantee_id: "agent".into(),
        grantee_name: "Agent".into(),
        spec: Spec {
            tool: "data_ingest_plan".into(),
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
        },
        uses_left: 1,
        created_ms: t0,
        revoked_ms: None,
        revoked_by: None,
        used: vec![],
    };
    let kind = ApprovalKind::Other(LIST_KIND.into());
    let payload = pl::payload(List::Terms, false, &sha, 18);
    let subject = pl::subject(List::Terms);
    let target = approval::new(
        "list1".into(),
        kind,
        subject.into(),
        pl::digest(subject, &payload),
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
    // Only the owner's own passkey decides it, and apply checks so again.
    let mut r = target.clone();
    let d = r.digest.clone();
    assert!(approval::decide(&mut r, true, &d, "someone-else", t0 + 3).is_err());
    assert!(approval::decide(&mut r, true, &d, "owner", t0 + 3).is_ok());
    assert!(pl::approver_refusal(&r, "owner").is_none());
    assert!(pl::approver_refusal(&r, "someone-else").is_some());
    let mut delegated = r.clone();
    delegated.delegated_by_grant = Some("grant1".into());
    assert!(pl::approver_refusal(&delegated, "owner").is_some());
    // Approved, it runs privacy_lists_apply.
    let follow = pigeon_capabilities::approvals::follow_up(&r)
        .unwrap()
        .unwrap();
    assert_eq!(follow.tool, APPLY_TOOL);
    assert_eq!(follow.args["plan"], "list1");
}
