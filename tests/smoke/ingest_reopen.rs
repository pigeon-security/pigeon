//! Large archives (docs/plans/ingest.md 13.2): an archive's inflation budget scales with its own
//! size, the ratio check still catches bombs, a zip whose walk does not fit the spool is kept
//! whole (`over_scratch`) while the run goes on, and `reopen_kept_archives` reads and opens again
//! the zips an earlier run kept whole instead of skipping them as unchanged.

use super::*;
use pigeon_ingest::archive::{EXPANSION_FACTOR, Flag};
use pigeon_ingest::manifest::{Extracted, ReopenKeptArchives, RunState};
use pigeon_ingest::unchanged::{Known, parse_flags};

const KIB: u64 = 1024;

/// A spool in memory that says it holds `0` bytes.
struct Tight(u64);
impl Spool for Tight {
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }
    fn free_bytes(&self) -> u64 {
        self.0
    }
}

fn go_spool(job: &JobSpec, source: &dyn Source, dest: &MemDest, spool: &dyn Spool) -> Report {
    let mut report = run(&Run {
        job,
        source,
        dest,
        spool,
        clock: &Fixed,
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    report.timings = None;
    report
}

fn top_line(lines: &[ManifestLine], key: &str) -> ManifestLine {
    lines
        .iter()
        .find(|l| l.origin.key == key && l.member.is_none())
        .unwrap_or_else(|| panic!("{key}"))
        .clone()
}

fn members_of(lines: &[ManifestLine], key: &str) -> Vec<ManifestLine> {
    lines
        .iter()
        .filter(|l| l.origin.key == key && l.member.is_some())
        .cloned()
        .collect()
}

/// The budget is the job's total (within the spool) or [`EXPANSION_FACTOR`] times the archive's
/// own size, whichever is more: a 54 GB Takeout zip may inflate to 216 GB, a small one still to
/// the floor, and never more than the spool holds by the floor alone.
#[test]
fn ingest_archive_budget_scales_with_its_size() {
    const GIB: u64 = 1 << 30;
    let limits = Limits::default();
    assert_eq!(EXPANSION_FACTOR, 4);
    assert_eq!(limits.for_archive(GIB, 160 * GIB).max_total_bytes, 32 * GIB);
    assert_eq!(
        limits.for_archive(54 * GIB, 160 * GIB).max_total_bytes,
        216 * GIB
    );
    assert_eq!(limits.for_archive(KIB, 8 * GIB).max_total_bytes, 8 * GIB);
    assert_eq!(
        limits.for_archive(3 * GIB, 8 * GIB).max_total_bytes,
        12 * GIB
    );
    // Nothing else changes.
    let scaled = limits.for_archive(54 * GIB, 160 * GIB);
    assert_eq!(
        (scaled.max_ratio, scaled.ratio_floor, scaled.max_depth),
        (limits.max_ratio, limits.ratio_floor, limits.max_depth)
    );
    assert_eq!(scaled.max_entries, limits.max_entries);
    assert_eq!(scaled.max_member_bytes, limits.max_member_bytes);
}

/// The source of the budget scenarios: media stored about 1:1 whose total is over the job's
/// floor (opened, as a Takeout zip now is), text inflating to hundreds of times its size in
/// members under the ratio check's floor (stopped by the total), and a bomb (stopped by the
/// ratio check), with loose files after.
fn budget_source() -> MemSource {
    let media = zip_with(&[
        ("Takeout/Photos/a.jpg", &noise(1, 40 * KIB as usize), false),
        ("Takeout/Photos/b.mp4", &noise(2, 40 * KIB as usize), false),
        ("Takeout/Photos/c.jpg", &noise(3, 40 * KIB as usize), false),
    ]);
    let text = "the same line again and again\n".repeat(500 * KIB as usize / 30);
    let packed = zip_with(&[
        ("one.log", text.as_bytes(), true),
        ("two.log", format!("{text}two").as_bytes(), true),
    ]);
    let bomb = zip_with(&[
        ("ok.txt", b"before the bomb\n", true),
        ("zeros.bin", &vec![0u8; 3 << 20], true),
    ]);
    let mut objs = BTreeMap::new();
    objs.insert("b/bomb.zip".to_string(), bomb);
    objs.insert("m/media.zip".to_string(), media);
    objs.insert("p/packed.zip".to_string(), packed);
    for i in 0..5 {
        objs.insert(format!("z/{i}.txt"), format!("after {i}\n").into_bytes());
    }
    MemSource {
        objs,
        page: 3,
        jitter_us: 50,
    }
}

/// With the job's floor below the media archive's size, it is opened completely (its budget is
/// four times its size), while the text packed hundreds of times over is still stopped by the
/// total and the bomb by its ratio. Under the default 32 GiB floor the bomb is caught by the
/// ratio alone. Serial and parallel engines decide the same.
#[test]
fn ingest_archive_cap_scales_and_bombs_are_still_caught() {
    let source = budget_source();
    let mut j = job("budget", false, 1);
    j.keep_archives = false;
    j.limits.max_total_bytes = 64 * KIB;
    let serial_dest = MemDest::default();
    let serial = go(&j, &source, &serial_dest);
    let lines = serial_dest.lines("budget");
    for threads in [4, 32] {
        let dest = MemDest::default();
        j.threads = threads;
        assert_eq!(serial, go(&j, &source, &dest), "threads {threads}");
        assert_eq!(lines, dest.lines("budget"), "threads {threads}");
    }
    assert_eq!(serial.state, RunState::Done);
    assert_nothing_lost(&lines, &serial_dest, false);

    let media = top_line(&lines, "m/media.zip");
    assert!(media.size > j.limits.max_total_bytes, "over the floor");
    assert_eq!(
        (media.verdict, media.reason),
        (Verdict::NotKept, Reason::Extracted)
    );
    assert!(media.flags.is_empty(), "{:?}", media.flags);
    assert_eq!(
        media.extracted,
        Some(Extracted {
            members: 3,
            member_bytes: 120 * KIB,
            reopened: false,
        })
    );
    let packed = top_line(&lines, "p/packed.zip");
    assert!(packed.flags.contains(&Flag::BombSuspect), "the total");
    assert_eq!(packed.verdict, Verdict::Upload, "kept whole");
    assert_eq!(packed.extracted, None);
    let bomb = top_line(&lines, "b/bomb.zip");
    assert!(bomb.flags.contains(&Flag::BombSuspect), "the ratio");
    assert_eq!(bomb.verdict, Verdict::Upload);
    assert_eq!(top_line(&lines, "z/4.txt").verdict, Verdict::Upload);

    // The default floor: the bomb's 3 MiB is far under it, so the ratio check alone stops it.
    let dest = MemDest::default();
    let mut d = job("default", false, 8);
    d.keep_archives = false;
    go(&d, &source, &dest);
    let lines = dest.lines("default");
    let bomb = top_line(&lines, "b/bomb.zip");
    assert!(bomb.flags.contains(&Flag::BombSuspect));
    assert_eq!(bomb.verdict, Verdict::Upload);
    assert_eq!(
        top_line(&lines, "p/packed.zip").verdict,
        Verdict::NotKept,
        "under the default floor the packed text is opened"
    );
}

/// A zip that fits the spool but whose walk does not (its own bytes and its largest member
/// together are more than the spool holds) is kept whole with `over_scratch`, no member read or
/// failed, and counted not opened; the archives and files after it are handled as usual. Serial
/// and parallel engines decide the same, keeping archives or not.
#[test]
fn ingest_archive_too_big_for_scratch_is_kept_whole() {
    let mut objs = BTreeMap::new();
    objs.insert(
        "s/scratch.zip".to_string(),
        zip_with(&[
            ("note.txt", b"a small note\n", true),
            ("video.mp4", &noise(9, 600 * KIB as usize), false),
        ]),
    );
    objs.insert(
        "t/small.zip".to_string(),
        zip_with(&[
            ("one.txt", b"small one\n", true),
            ("two.txt", b"small two\n", true),
        ]),
    );
    for i in 0..4 {
        objs.insert(format!("u/{i}.txt"), format!("after {i}\n").into_bytes());
    }
    let source = MemSource {
        objs,
        page: 2,
        jitter_us: 50,
    };
    let spool = Tight(1 << 20);
    for keep in [true, false] {
        let mut j = job("scratch", false, 1);
        j.keep_archives = keep;
        let serial_dest = MemDest::default();
        let serial = go_spool(&j, &source, &serial_dest, &spool);
        let lines = serial_dest.lines("scratch");
        for threads in [3, 16] {
            let dest = MemDest::default();
            j.threads = threads;
            let parallel = go_spool(&j, &source, &dest, &spool);
            assert_eq!(serial, parallel, "keep {keep}, threads {threads}");
            assert_eq!(
                lines,
                dest.lines("scratch"),
                "keep {keep}, threads {threads}"
            );
        }
        assert_eq!(serial.state, RunState::Done, "the run goes on");
        assert_eq!(serial.counters.failed, 0);
        let big = top_line(&lines, "s/scratch.zip");
        assert_eq!(big.flags, vec![Flag::OverScratch], "keep {keep}");
        assert_eq!(big.verdict, Verdict::Upload, "kept whole");
        assert_eq!(big.extracted, None);
        assert!(serial_dest.get(&blob_key(&big.sha256)).is_some());
        assert!(members_of(&lines, "s/scratch.zip").is_empty(), "not opened");
        assert!(
            serial
                .not_opened
                .iter()
                .any(|l| l.origin.key == "s/scratch.zip"),
            "listed as not opened"
        );
        assert_eq!(serial.counters.archives_not_opened, 1);
        assert_eq!(members_of(&lines, "t/small.zip").len(), 2);
        let small = top_line(&lines, "t/small.zip");
        let expected = if keep {
            Verdict::Upload
        } else {
            Verdict::NotKept
        };
        assert_eq!(small.verdict, expected);
        assert_eq!(top_line(&lines, "u/3.txt").verdict, Verdict::Upload);
        assert_nothing_lost(&lines, &serial_dest, false);
    }
}

/// The index's flags reach the runner, unknown ones left out; only a zip whose stored line says
/// it was kept whole is one to open again, and an older Data Worker's reply (no flags) names
/// none.
#[test]
fn ingest_known_kept_whole_needs_a_zip_kept_whole() {
    use pigeon_ingest::metrics::Kind;
    assert_eq!(
        parse_flags("bomb_suspect,unsafe_path,a_flag_from_later,"),
        vec![Flag::BombSuspect, Flag::UnsafePath]
    );
    assert_eq!(parse_flags(""), Vec::<Flag>::new());
    let zip = Known {
        etag: Some("\"e\"".into()),
        size: 10,
        sha256: "a".repeat(64),
        blake3: "b".repeat(64),
        mime: "application/zip".into(),
        kind: Kind::Archive,
        flags: vec![Flag::TooManyEntries],
    };
    assert!(zip.kept_whole());
    for flag in [
        Flag::NotOpened,
        Flag::OverSpool,
        Flag::OverScratch,
        Flag::BombSuspect,
        Flag::TooManyEntries,
    ] {
        let k = Known {
            flags: vec![Flag::UnsafePath, flag],
            ..zip.clone()
        };
        assert!(k.kept_whole(), "{flag:?}");
    }
    for flags in [vec![], vec![Flag::UnsafePath], vec![Flag::DuplicateNames]] {
        let k = Known {
            flags,
            ..zip.clone()
        };
        assert!(!k.kept_whole());
    }
    // A document kept whole is not a zip to open.
    let docx = Known {
        mime: "application/vnd.openxmlformats-officedocument.wordprocessingml.document".into(),
        kind: Kind::Document,
        flags: vec![Flag::NotOpened],
        ..zip.clone()
    };
    assert!(!docx.kept_whole());
    let old: Known = serde_json::from_value(serde_json::json!({
        "etag": "\"e\"", "size": 10, "sha256": "a".repeat(64), "blake3": "b".repeat(64),
        "mime": "application/zip", "kind": "archive",
    }))
    .unwrap();
    assert!(old.flags.is_empty() && !old.kept_whole());
    let line = serde_json::to_value(&zip).unwrap();
    assert_eq!(line["flags"], serde_json::json!(["too_many_entries"]));
}

/// A first live run (archives kept, at most 3 entries) over a loose file, a document, a zip it
/// opens completely and a zip of 5 members it stops (`too_many_entries`, stored whole), indexed.
fn reopen_setup() -> (MemSource, HashMap<String, String>, Indexed) {
    let mut objs = BTreeMap::new();
    objs.insert("a/loose.txt".to_string(), b"a loose file\n".to_vec());
    objs.insert(
        "d/report.docx".to_string(),
        office("word/document.xml", "a report"),
    );
    objs.insert(
        "p/plain.zip".to_string(),
        zip_with(&[
            ("p1.txt", b"plain one\n", true),
            ("p2.txt", b"plain two\n", true),
        ]),
    );
    let many: Vec<(String, Vec<u8>)> = (0..5)
        .map(|i| (format!("photos/{i}.jpg"), noise(20 + i, 2048)))
        .collect();
    let refs: Vec<(&str, &[u8], bool)> = many
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice(), false))
        .collect();
    objs.insert("z/many.zip".to_string(), zip_with(&refs));
    let source = MemSource {
        objs,
        page: 2,
        jitter_us: 50,
    };
    let etags: HashMap<String, String> = source
        .objs
        .keys()
        .map(|k| (k.clone(), format!("\"{k}-v1\"")))
        .collect();
    let dest = Indexed {
        dest: MemDest::default(),
        db: Mutex::new(index_db()),
        broken: false,
        asked: AtomicU64::new(0),
    };
    let tagged = Tagged {
        inner: &source,
        etags: etags.clone(),
        opened: Mutex::new(Vec::new()),
    };
    let mut first = job("first", false, 4);
    first.limits.max_entries = 3;
    let report = go_indexed(&first, &tagged, &dest);
    assert_eq!(report.counters.failed, 0);
    let many = top_line(&dest.dest.lines("first"), "z/many.zip");
    assert!(many.flags.contains(&Flag::TooManyEntries));
    assert_eq!(many.verdict, Verdict::Upload);
    index_run(&dest.db.lock().unwrap(), &dest.dest, "first", false, false);
    (source, etags, dest)
}

/// Runs over the source of [`reopen_setup`] as `job`, answering the keys read and the lines.
fn reopen_run(job: &JobSpec) -> (Report, Vec<String>, Vec<ManifestLine>, Indexed) {
    let (source, etags, dest) = reopen_setup();
    let tagged = Tagged {
        inner: &source,
        etags,
        opened: Mutex::new(Vec::new()),
    };
    let report = go_indexed(job, &tagged, &dest);
    let mut opened = tagged.opened.lock().unwrap().clone();
    opened.sort();
    let lines = dest.dest.lines(&job.run);
    (report, opened, lines, dest)
}

/// Without `reopen_kept_archives` every object of the first run is `unchanged`, the zip it kept
/// whole included. With it, that zip alone is read again and opened under the new limits; its
/// members are stored or found in R2, and with `keep_archives` false it is recorded `not_kept`
/// with the proof that it was opened completely (`extracted`, `reopened`), its blob left in R2.
/// Kept archives record it `duplicate` with its members; still too many entries, it stays a
/// duplicate kept whole and nothing is written. Serial and parallel engines decide the same.
#[test]
fn ingest_reopens_archives_kept_whole_only_when_asked() {
    let mut runs = Vec::new();
    for threads in [1, 8] {
        // Not asked: nothing is read.
        let mut plain = job("again", false, threads);
        plain.keep_archives = false;
        let (report, opened, lines, _) = reopen_run(&plain);
        assert!(opened.is_empty(), "{opened:?}");
        assert_eq!(report.counters.unchanged, 4);
        assert_eq!(top_line(&lines, "z/many.zip").verdict, Verdict::Unchanged);

        // Asked, archives not kept.
        let mut reopen = plain.clone();
        reopen.run = "reopen".into();
        reopen.reopen_kept_archives = ReopenKeptArchives::Incomplete;
        let (report, opened, lines, dest) = reopen_run(&reopen);
        assert_eq!(
            opened,
            vec!["z/many.zip"],
            "only the zip kept whole is read"
        );
        assert_eq!(report.counters.unchanged, 3);
        for key in ["a/loose.txt", "d/report.docx", "p/plain.zip"] {
            assert_eq!(top_line(&lines, key).verdict, Verdict::Unchanged, "{key}");
        }
        let many = top_line(&lines, "z/many.zip");
        assert_eq!(
            (many.verdict, many.reason),
            (Verdict::NotKept, Reason::Extracted)
        );
        assert_eq!(many.r2_key, None);
        assert!(many.flags.is_empty(), "{:?}", many.flags);
        assert_eq!(
            many.extracted,
            Some(Extracted {
                members: 5,
                member_bytes: 5 * 2048,
                reopened: true,
            })
        );
        let members = members_of(&lines, "z/many.zip");
        assert_eq!(members.len(), 5);
        let stored_before = members
            .iter()
            .filter(|m| m.verdict == Verdict::Duplicate && m.reason == Reason::InR2)
            .count();
        assert_eq!(stored_before, 3, "the members the first run stored");
        assert_eq!(
            members
                .iter()
                .filter(|m| m.verdict == Verdict::Upload)
                .count(),
            2
        );
        assert!(
            dest.dest.get(&blob_key(&many.sha256)).is_some(),
            "the blob stays for a deletion tool to remove"
        );
        assert_eq!(report.counters.archives_not_kept, 1);
        assert_nothing_lost(&lines, &dest.dest, false);
        // The proof survives the manifest's JSON as the deletion tool reads it.
        let text = serde_json::to_value(&many).unwrap();
        assert_eq!(
            text["extracted"],
            serde_json::json!({"members": 5, "member_bytes": 10240, "reopened": true})
        );
        runs.push((report, lines));

        // Asked, archives kept: a duplicate with its members, no proof.
        let mut kept = reopen.clone();
        kept.run = "kept".into();
        kept.keep_archives = true;
        let (_, opened, lines, _) = reopen_run(&kept);
        assert_eq!(opened, vec!["z/many.zip"]);
        let many = top_line(&lines, "z/many.zip");
        assert_eq!(many.verdict, Verdict::Duplicate);
        assert!(many.flags.is_empty());
        assert_eq!(many.extracted, None);
        assert_eq!(members_of(&lines, "z/many.zip").len(), 5);

        // Asked, still too many entries: kept whole as it is, nothing written.
        let mut still = reopen.clone();
        still.run = "still".into();
        still.limits.max_entries = 3;
        let (source, etags, dest) = reopen_setup();
        let puts = dest.dest.blob_puts.load(Ordering::SeqCst);
        let tagged = Tagged {
            inner: &source,
            etags,
            opened: Mutex::new(Vec::new()),
        };
        go_indexed(&still, &tagged, &dest);
        let lines = dest.dest.lines("still");
        let many = top_line(&lines, "z/many.zip");
        assert_eq!(many.verdict, Verdict::Duplicate);
        assert!(many.flags.contains(&Flag::TooManyEntries));
        assert_eq!(many.extracted, None);
        assert_eq!(dest.dest.blob_puts.load(Ordering::SeqCst), puts);
    }
    assert_eq!(runs[0], runs[1], "serial and parallel decide the same");
}

/// Reopen two fully extracted, kept ZIPs and check the deletion judge against the real
/// manifests, index, and evidence projection. Boolean true still skips both.
#[test]
fn ingest_reopens_all_kept_zips_with_reviewable_evidence() {
    use pigeon_ingest::archive_delete::{
        RunFacts, blob_facts, judge, judge_run, projected_parts, with_projection,
    };
    use pigeon_ingest::manifest::{checkpoint_key, report_key, status_key};

    let keys = ["a.zip", "b.zip"];
    let source = MemSource {
        objs: keys
            .iter()
            .map(|key| {
                (
                    key.to_string(),
                    zip_with(&[("file.txt", key.as_bytes(), false)]),
                )
            })
            .collect(),
        page: 2,
        jitter_us: 0,
    };
    let tagged = Tagged {
        inner: &source,
        etags: keys
            .iter()
            .map(|key| (key.to_string(), "v1".into()))
            .collect(),
        opened: Mutex::new(Vec::new()),
    };
    for threads in [1, 4] {
        let dest = Indexed {
            dest: MemDest::default(),
            db: Mutex::new(index_db()),
            broken: false,
            asked: AtomicU64::new(0),
        };
        let first = job("kept", false, threads);
        let report = go_indexed(&first, &tagged, &dest);
        assert_eq!(report.state, RunState::Done);
        let kept = dest.dest.lines(&first.run);
        for key in keys {
            let top = top_line(&kept, key);
            assert_eq!(top.verdict, Verdict::Upload);
            assert!(top.flags.is_empty());
            let members = members_of(&kept, key);
            assert_eq!(members.len(), 1);
            assert_eq!(members[0].verdict, Verdict::Upload);
        }
        index_run(
            &dest.db.lock().unwrap(),
            &dest.dest,
            &first.run,
            false,
            false,
        );
        tagged.opened.lock().unwrap().clear();
        let puts = dest.dest.blob_puts.load(Ordering::SeqCst);

        let mut again = job("incomplete", false, threads);
        again.keep_archives = false;
        again.reopen_kept_archives = ReopenKeptArchives::Incomplete;
        let report = go_indexed(&again, &tagged, &dest);
        assert_eq!(report.counters.unchanged, 2);
        assert!(tagged.opened.lock().unwrap().is_empty());

        again.run = "all".into();
        again.reopen_kept_archives = ReopenKeptArchives::All;
        let report = go_indexed(&again, &tagged, &dest);
        assert_eq!(report.state, RunState::Done);
        assert_eq!(report.counters.archives_not_kept, 2);
        let mut opened = std::mem::take(&mut *tagged.opened.lock().unwrap());
        opened.sort();
        assert_eq!(opened, keys);
        assert_eq!(dest.dest.blob_puts.load(Ordering::SeqCst), puts);
        let lines = dest.dest.lines(&again.run);

        let store = ArchiveStore::new();
        for j in [&first, &again] {
            for (seq, key) in dest.dest.part_keys(&j.run).iter().enumerate() {
                let text = String::from_utf8(dest.dest.get(key).unwrap()).unwrap();
                let part: Vec<ManifestLine> = text
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                store.index(j, seq as u64, &part);
            }
        }
        let checkpoint: Checkpoint =
            serde_json::from_slice(&dest.dest.get(&checkpoint_key(&again.run)).unwrap()).unwrap();
        let rows = sql_rows(&store.catalog, &projected_parts(&again.run, checkpoint.seq));
        let facts = with_projection(
            RunFacts {
                instance: again.instance.clone(),
                run: again.run.clone(),
                job: Some(again.clone()),
                status: serde_json::from_slice(&dest.dest.get(&status_key(&again.run)).unwrap())
                    .unwrap(),
                report: serde_json::from_slice(&dest.dest.get(&report_key(&again.run)).unwrap())
                    .unwrap(),
                checkpoint: Some(checkpoint.clone()),
                ..RunFacts::default()
            },
            &rows,
        );
        let run = judge_run(&facts).unwrap();
        assert_eq!(run.parts, checkpoint.seq);
        for key in keys {
            let top = top_line(&lines, key);
            assert_eq!(
                (top.verdict, top.reason),
                (Verdict::NotKept, Reason::Extracted)
            );
            assert_eq!(
                top.extracted,
                Some(Extracted {
                    members: 1,
                    member_bytes: key.len() as u64,
                    reopened: true,
                })
            );
            assert_eq!(top.r2_key, None);
            assert!(dest.dest.get(&blob_key(&top.sha256)).is_some());
            let blob =
                crate::core::token_block_on(blob_facts(&store, &again.run, &top.sha256)).unwrap();
            assert_eq!((blob.covered, blob.sightings), (1, 1));
            let evidence = judge(&run, &blob).unwrap();
            assert!(evidence.reopened);
            assert_eq!(evidence.sightings, vec![top.id]);
        }
    }
}

/// Validate the DigitalOcean option after resolving continuation defaults, and check the job
/// JSON bound to approval: old plans retain their boolean representation.
#[test]
fn ingest_digitalocean_plan_reopen_kept_archives() {
    use ReopenKeptArchives::{All, Incomplete, Off};
    use pigeon_capabilities::ingest::digitalocean::{archive_options, reopen_line, reopen_option};
    use serde_json::{Value, json};

    let parse = |args: Value, prior: Option<&JobSpec>| {
        let (keep, _) = archive_options(&args, prior).unwrap();
        reopen_option(&args, prior, keep)
    };
    assert_eq!(parse(json!({}), None).unwrap(), Off);
    assert_eq!(
        parse(json!({"reopen_kept_archives": null}), None).unwrap(),
        Off
    );
    assert_eq!(
        parse(json!({"reopen_kept_archives": false}), None).unwrap(),
        Off
    );
    assert_eq!(
        parse(json!({"reopen_kept_archives": true}), None).unwrap(),
        Incomplete
    );
    for value in [
        json!("yes"),
        json!("true"),
        json!("All"),
        json!(1),
        json!(["all"]),
        json!({"all": null}),
    ] {
        assert!(matches!(
            parse(json!({"reopen_kept_archives": value}), None),
            Err(worker::Error::RustError(why)) if why == "reopen_kept_archives must be true, false, or \"all\""
        ));
    }
    let all = json!({"reopen_kept_archives": "all", "keep_archives": false});
    assert_eq!(parse(all, None).unwrap(), All);
    let incompatible = "reopen_kept_archives \"all\" requires keep_archives false";
    for keep in [json!({}), json!({"keep_archives": true})] {
        let mut args = keep;
        args["reopen_kept_archives"] = json!("all");
        assert!(
            matches!(parse(args, None), Err(worker::Error::RustError(why)) if why == incompatible)
        );
    }

    let mut prior = job("prior", false, 4);
    prior.reopen_kept_archives = Incomplete;
    assert_eq!(parse(json!({}), Some(&prior)).unwrap(), Incomplete);
    prior.reopen_kept_archives = All;
    prior.keep_archives = false;
    assert_eq!(parse(json!({}), Some(&prior)).unwrap(), All);
    assert_eq!(
        parse(json!({"reopen_kept_archives": null}), Some(&prior)).unwrap(),
        All
    );
    assert!(matches!(
        parse(json!({"keep_archives": true}), Some(&prior)),
        Err(worker::Error::RustError(why)) if why == incompatible
    ));
    assert_eq!(
        parse(
            json!({"keep_archives": true, "reopen_kept_archives": false}),
            Some(&prior)
        )
        .unwrap(),
        Off
    );
    assert!(reopen_line(Off).is_none());
    assert!(
        reopen_line(Incomplete)
            .unwrap()
            .contains("without opening it completely")
    );
    assert!(
        reopen_line(All)
            .unwrap()
            .contains("including ZIPs opened completely")
    );

    let field = "reopen_kept_archives";
    for (mode, wire) in [
        (Off, None),
        (Incomplete, Some(json!(true))),
        (All, Some(json!("all"))),
    ] {
        prior.reopen_kept_archives = mode;
        let payload = serde_json::to_value(&prior).unwrap();
        assert_eq!(payload.get(field), wire.as_ref());
        assert_eq!(serde_json::from_value::<JobSpec>(payload).unwrap(), prior);
    }
    let mut old = serde_json::to_value(job("old", false, 4)).unwrap();
    old[field] = json!(false);
    let back: JobSpec = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(back.reopen_kept_archives, Off);
    for value in [
        json!(null),
        json!("false"),
        json!({"all": null}),
        json!(["all"]),
    ] {
        old[field] = value;
        assert!(serde_json::from_value::<JobSpec>(old.clone()).is_err());
    }
}
/// The old run lists the source; the exact-key runs must use HEAD instead.
struct ExactReopenSource<'a> {
    tagged: Tagged<'a>,
    exact: bool,
}

impl Source for ExactReopenSource<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        assert!(!self.exact, "an exact-key run must not list the source");
        self.tagged.list(after, token)
    }

    fn head_object(&self, key: &str) -> Result<Option<Object>, Error> {
        Ok(self.tagged.inner.objs.get(key).map(|bytes| Object {
            key: key.into(),
            size: bytes.len() as u64,
            etag: self.tagged.etags.get(key).cloned(),
            modified: None,
        }))
    }

    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        self.tagged.open(key)
    }
}

/// A fully opened archive was kept at two source keys. Deletion review needs both sightings
/// to be not kept in the new run, but one complete reopened extraction suffices.
#[test]
fn ingest_exact_keys_reopen_fully_opened_archive_for_delete_review() {
    use pigeon_ingest::archive_delete::{self, Review, RunFacts};
    use pigeon_ingest::manifest::status_key;
    use serde_json::json;

    let keys = ["synthetic/copy-a.zip", "synthetic/copy-b.zip"];
    let payloads = [b"first member\n".as_slice(), b"second member\n".as_slice()];
    let bytes = zip_with(&[
        ("one.txt", payloads[0], false),
        ("two.txt", payloads[1], false),
    ]);
    let source = MemSource {
        objs: keys
            .into_iter()
            .map(|key| (key.into(), bytes.clone()))
            .collect(),
        page: 2,
        jitter_us: 0,
    };

    // Give each case the same starting index and blobs, with no evidence from the other case.
    for selected in [&keys[..], &keys[..1]] {
        let mut source = ExactReopenSource {
            tagged: Tagged {
                inner: &source,
                etags: keys
                    .into_iter()
                    .map(|key| (key.into(), "\"v1\"".into()))
                    .collect(),
                opened: Mutex::new(Vec::new()),
            },
            exact: false,
        };
        let dest = Indexed {
            dest: MemDest::default(),
            db: Mutex::new(index_db()),
            broken: false,
            asked: AtomicU64::new(0),
        };
        let store = ArchiveStore::new();
        let mut old = job("kept", false, 2);
        old.keep_archives = true;
        let report = go_indexed(&old, &source, &dest);
        assert_eq!(report.state, RunState::Done);
        assert_eq!(report.counters.failed, 0);
        let old_lines = dest.dest.lines(&old.run);
        let kept = top_line(&old_lines, keys[0]);
        let other = top_line(&old_lines, keys[1]);
        assert_eq!(kept.verdict, Verdict::Upload);
        assert_eq!(other.verdict, Verdict::Duplicate);
        assert_eq!(other.sha256, kept.sha256);
        assert!(kept.flags.is_empty(), "{:?}", kept.flags);
        assert_eq!(members_of(&old_lines, keys[0]).len(), payloads.len());
        assert_nothing_lost(&old_lines, &dest.dest, false);
        index_run(&dest.db.lock().unwrap(), &dest.dest, &old.run, false, false);
        index_run(&store.db, &dest.dest, &old.run, false, false);

        source.exact = true;
        let mut reopen = job("exact-reopen", false, 2);
        reopen.keep_archives = false;
        reopen.keys = Some(selected.iter().map(|key| (*key).into()).collect());
        let mut spec = serde_json::to_value(reopen).unwrap();
        spec["reopen_kept_archives"] = json!("all");
        let reopen: JobSpec = serde_json::from_value(spec).unwrap();
        let report = go_indexed(&reopen, &source, &dest);
        assert_eq!(report.state, RunState::Done);
        assert_eq!(report.counters.failed, 0);
        let lines = dest.dest.lines(&reopen.run);
        let tops: Vec<_> = lines.iter().filter(|line| line.member.is_none()).collect();
        assert_eq!(tops.len(), selected.len());
        for key in selected {
            let top = top_line(&lines, key);
            assert_eq!(top.verdict, Verdict::NotKept, "{key}");
            assert_eq!(top.sha256, kept.sha256);
        }
        let extracted = tops
            .iter()
            .find(|line| {
                line.reason == Reason::Extracted
                    && line.extracted.as_ref().is_some_and(|x| x.reopened)
            })
            .expect("at least one complete reopened extraction");
        let members = members_of(&lines, &extracted.origin.key);
        assert_eq!(members.len(), payloads.len());
        for (member, payload) in members.iter().zip(payloads) {
            assert_eq!(archive_delete::member_class(member), 2);
            assert_eq!(
                dest.dest.get(&blob_key(&member.sha256)).as_deref(),
                Some(payload)
            );
        }

        let checkpoint: Checkpoint =
            serde_json::from_slice(&dest.dest.get(&checkpoint_key(&reopen.run)).unwrap()).unwrap();
        for seq in 0..checkpoint.seq {
            let key = pigeon_ingest::manifest::part_key(&reopen.run, seq);
            let body = String::from_utf8(dest.dest.get(&key).unwrap()).unwrap();
            let part: Vec<ManifestLine> = body
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            store.index(&reopen, seq, &part);
        }
        let archive = blob_key(&kept.sha256);
        assert_eq!(dest.dest.get(&archive).as_deref(), Some(bytes.as_slice()));
        store
            .objs
            .borrow_mut()
            .insert(archive, (kept.size, Some(kept.sha256.clone())));
        let facts = RunFacts {
            instance: reopen.instance.clone(),
            run: reopen.run.clone(),
            job: Some(reopen.clone()),
            status: Some(
                serde_json::from_slice(&dest.dest.get(&status_key(&reopen.run)).unwrap()).unwrap(),
            ),
            report: Some(report),
            checkpoint: Some(checkpoint.clone()),
            projected: 0,
            invalid: 0,
        };
        let rows = sql_rows(
            &store.catalog,
            &archive_delete::projected_parts(&reopen.run, checkpoint.seq),
        );
        let facts = archive_delete::with_projection(facts, &rows);
        let answer = archive_review(
            &store,
            &facts,
            Review {
                run: reopen.run,
                ..Review::default()
            },
        );
        assert!(answer["run_refused"].is_null(), "{answer}");
        if selected.len() == keys.len() {
            assert_eq!(answer["refused"], json!([]), "{answer}");
            assert_eq!(answer["eligible"].as_array().unwrap().len(), 1, "{answer}");
            let eligible = &answer["eligible"][0];
            assert_eq!(eligible["sha256"], kept.sha256.as_str());
            assert_eq!(eligible["evidence"]["reopened"], true);
            assert_eq!(eligible["evidence"]["members"], payloads.len());
            let mut sightings = [kept.id, other.id];
            sightings.sort();
            assert_eq!(eligible["evidence"]["sightings"], json!(sightings));
        } else {
            assert_eq!(answer["eligible"], json!([]), "{answer}");
            assert_eq!(answer["refused"].as_array().unwrap().len(), 1, "{answer}");
            assert_eq!(answer["refused"][0]["sha256"], kept.sha256.as_str());
            assert_eq!(answer["refused"][0]["reason"], "referenced_elsewhere");
        }
    }
}
