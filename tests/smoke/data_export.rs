//! The Data export (docs/plans/data-export.md): a store copied to a B2 bucket of its own as plain
//! files. Its naming (type folders, safe names, collisions, zips, mail), its index lines and
//! object headers, its large copies' ranges, the record's `data.export`, the plan's binding and
//! the start and status tools' pure parts. Placeholders only.

use std::collections::BTreeSet;

use pigeon_capabilities::data_export::{self, Run};
use pigeon_capabilities::data_store;
use pigeon_capabilities::instances::{
    data_plan::{self, QueueConsumer, SeenData},
    plan::{self, Ledger, Step},
    record::Instance,
};
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::export::{
    self, Binding, Blob, IndexFile, IndexRow, Large, Mode, Origin, Progress, Report, Sighting,
    Tally,
};
use serde_json::{Value, json};

const SHA_A: &str = "aaaaaaaa11111111bbbbbbbb22222222cccccccc33333333dddddddd44444444";
const SHA_B: &str = "aaaaaaaa99999999bbbbbbbb22222222cccccccc33333333dddddddd44444444";
const SHA_C: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const ENDPOINT: &str = "https://s3.ca-east-006.backblazeb2.com";

/// A Data store with a B2 backup and its Jobs audit bucket, in a dedicated linked account;
/// `export` its `data.export`, if any.
fn record(export: Option<Value>) -> Instance {
    let mut data = json!({
        "placement": "own_worker",
        "backup": {"bucket": "example-backup-bucket", "endpoint": ENDPOINT,
            "region": "ca-east-006"},
    });
    if let Some(e) = export {
        data["export"] = e;
    }
    serde_json::from_value(json!({
        "id": "tenant-a",
        "title": "tenant-a",
        "account": {"kind": "linked", "account_id": "00000000000000000000000000000001"},
        "data": data,
        "jobs": {"audit_bucket": "tenant-a-jobs-audit"},
        "version": 7
    }))
    .unwrap()
}

fn export_value(mode: &str, round: u32) -> Value {
    let mut e = json!({"bucket": "example-export-bucket", "endpoint": ENDPOINT,
        "region": "ca-east-006", "mode": mode});
    if round > 0 {
        e["round"] = json!(round);
    }
    e
}

fn sighting(id: &str, sha: &str, key: &str, member: Option<&str>, flags: &str) -> Sighting {
    Sighting {
        id: id.into(),
        sha256: sha.into(),
        key: key.into(),
        member_path: member.map(str::to_string),
        modified: Some("2025-03-14T10:00:00Z".into()),
        decision: "upload".into(),
        flags: flags.into(),
        seen_ms: 1,
    }
}

fn blob(sha: &str, mime: &str, sightings: Vec<Sighting>, has_members: bool) -> Blob {
    Blob {
        sha256: sha.into(),
        size: 10,
        mime: mime.into(),
        r2_key: format!("blobs/sha256/{sha}"),
        first_seen_ms: 1_741_946_400_000,
        sightings,
        has_members,
    }
}

/// Files are named by their first sighting and grouped by their own extension, canonical and
/// lower case; a name without one gets one from its content type, else goes to `no-extension/`;
/// unsafe names are made safe; zips are unpacked unless opened partly; and two contents never
/// share a path, case folded, the later one taking `-<sha8>` (then `-<sha16>`).
#[test]
fn data_export_names_files_by_type_and_settles_collisions() {
    // Extensions.
    assert_eq!(export::canonical_ext("JPEG"), "jpg");
    assert_eq!(export::canonical_ext("tif"), "tiff");
    assert_eq!(export::canonical_ext("Docx"), "docx");
    assert_eq!(export::raw_ext("report.final.PDF"), Some("PDF"));
    assert_eq!(export::raw_ext(".bashrc"), None);
    assert_eq!(export::raw_ext("notes."), None);
    assert_eq!(export::raw_ext("v1.2"), None);

    let t = export::typed("IMG_1.JPEG", "application/octet-stream");
    assert_eq!((t.folder.as_str(), t.name.as_str()), ("jpg", "IMG_1.jpg"));
    assert_eq!(t.content_type, "image/jpeg");
    assert!(!t.ext_added);
    let t = export::typed("scan", "application/pdf");
    assert_eq!((t.folder.as_str(), t.name.as_str()), ("pdf", "scan.pdf"));
    assert!(t.ext_added);
    let t = export::typed("blob", "application/octet-stream");
    assert_eq!(t.folder, export::NO_EXTENSION);
    assert_eq!(t.name, "blob");
    // The file's own extension wins over a sniff.
    let t = export::typed("clip.mov", "application/zip");
    assert_eq!(
        (t.folder.as_str(), t.content_type.as_str()),
        ("mov", "video/quicktime")
    );

    // Safe names.
    assert_eq!(export::sanitize("a/b\\c"), ("a_b_c".to_string(), true));
    assert_eq!(export::sanitize("  ..  "), ("unnamed".to_string(), true));
    assert_eq!(
        export::sanitize("plain.txt"),
        ("plain.txt".to_string(), false)
    );
    let long = format!("{}.docx", "x".repeat(400));
    let (cut, changed) = export::sanitize(&long);
    assert!(changed && cut.len() <= export::NAME_MAX && cut.ends_with(".docx"));
    assert_eq!(export::base_name("a/b/c.pdf"), "c.pdf");
    assert_eq!(export::base_name("a\\b\\c.pdf"), "c.pdf");

    // A top-level file, by its first sighting; the later sightings are its duplicates.
    let file = blob(
        SHA_A,
        "application/pdf",
        vec![
            sighting("s1", SHA_A, "takeout/Report.PDF", None, "[]"),
            sighting("s2", SHA_A, "other/copy-of-report.pdf", None, "[]"),
        ],
        false,
    );
    let named = export::name_blob(&file);
    assert_eq!(named.path, "pdf/Report.pdf");
    assert_eq!(named.origin, Origin::File);
    assert_eq!(named.source_id.as_deref(), Some("s1"));
    assert_eq!(named.state(), export::state::NAMED);

    // A zip member, by its path in the zip.
    let member = blob(
        SHA_C,
        "image/png",
        vec![sighting(
            "s3",
            SHA_C,
            "archive.zip",
            Some("photos/beach.png"),
            "[]",
        )],
        false,
    );
    let named_member = export::name_blob(&member);
    assert_eq!(named_member.path, "png/beach.png");
    assert_eq!(named_member.origin, Origin::Member);

    // A zip opened completely is unpacked (no path, skipped); one opened partly is kept whole;
    // a document bundle (docx) is never unpacked.
    let zip = |flags: &str| {
        blob(
            SHA_B,
            "application/zip",
            vec![sighting("s4", SHA_B, "archive.zip", None, flags)],
            true,
        )
    };
    let unpacked = export::name_blob(&zip("[]"));
    assert_eq!(unpacked.origin, Origin::Unpacked);
    assert_eq!(unpacked.state(), export::state::SKIPPED);
    assert_eq!(
        unpacked.key_for(&unpacked.path),
        format!("unpacked:{SHA_B}")
    );
    let whole = export::name_blob(&zip(r#"["encrypted"]"#));
    assert_eq!(whole.origin, Origin::ZipWhole);
    assert_eq!(whole.path, "zip/archive.zip");
    assert!(export::incomplete("not json"));
    assert!(!export::incomplete("[]"));
    assert_eq!(export::zip_origin("docx", true, false), None);
    assert_eq!(export::zip_origin("zip", false, false), None);

    // An .eml file is named as mail.
    let eml = blob(
        SHA_C,
        "message/rfc822",
        vec![sighting("s5", SHA_C, "mail/old.eml", None, "[]")],
        false,
    );
    let named_eml = export::name_blob(&eml);
    assert!(
        named_eml.path.starts_with("eml/2025-03-14-"),
        "{}",
        named_eml.path
    );
    assert!(named_eml.fixed);

    // Collisions: case folded, against what is stored and the page's earlier rows.
    let other = blob(
        SHA_B,
        "application/pdf",
        vec![sighting("s6", SHA_B, "x/report.pdf", None, "[]")],
        false,
    );
    let named_other = export::name_blob(&other);
    let rows = vec![named.clone(), named_other.clone(), unpacked.clone()];
    let settled = export::settle(&rows, &BTreeSet::new());
    assert_eq!(settled[0], ("pdf/Report.pdf".to_string(), false));
    assert_eq!(settled[1], ("pdf/report-aaaaaaaa.pdf".to_string(), true));
    assert_eq!(settled[2], (String::new(), false));
    // Already stored: the first takes the suffix; the second, sharing its 8 digits, the wide one.
    let taken: BTreeSet<String> = ["pdf/report.pdf".to_string()].into();
    let settled = export::settle(&rows[..2], &taken);
    assert_eq!(settled[0], ("pdf/Report-aaaaaaaa.pdf".to_string(), true));
    assert_eq!(
        settled[1],
        ("pdf/report-aaaaaaaa99999999.pdf".to_string(), true)
    );
    // The page checks every path it may take.
    let keys = export::candidate_keys(&rows);
    for k in [
        "pdf/report.pdf",
        "pdf/report-aaaaaaaa.pdf",
        "pdf/report-aaaaaaaa11111111.pdf",
        "pdf/report-aaaaaaaa99999999.pdf",
    ] {
        assert!(keys.contains(&k.to_string()), "{k} in {keys:?}");
    }
    assert!(!keys.iter().any(|k| k.starts_with("unpacked:")));
    // Naming is the same every time.
    assert_eq!(export::name_blob(&file), named);
}

/// Mail is `eml/YYYY-MM-DD-<uuid>.eml`: dated by its `Date:` header, else its first sighting,
/// else the time it was seen; the UUID (version 8) is the same for the same message.
#[test]
fn data_export_names_mail_by_date_and_uuid() {
    let uuid = export::uuid_of(SHA_C);
    assert_eq!(uuid, "01234567-89ab-8def-8123-456789abcdef");
    assert_eq!(uuid.len(), 36);
    assert_eq!(&uuid[14..15], "8");
    assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"));
    assert_eq!(
        export::uuid_of("short"),
        "00000000-0000-8000-8000-000000000000"
    );

    assert_eq!(
        export::header_date("Fri, 14 Mar 2025 10:00:00 +0000"),
        Some((2025, 3, 14))
    );
    assert_eq!(
        export::header_date("3 Jan 2024 08:00 -0500"),
        Some((2024, 1, 3))
    );
    assert_eq!(export::header_date("not a date"), None);
    assert_eq!(
        export::iso_date("2024-02-29T00:00:00Z"),
        Some((2024, 2, 29))
    );
    assert_eq!(export::ms_date(0), (1970, 1, 1));
    assert_eq!(export::ms_date(1_796_083_200_000), (2026, 12, 1));

    assert_eq!(
        export::eml_path(SHA_C, Some("Fri, 14 Mar 2025 10:00:00 +0000"), None, 0),
        format!("eml/2025-03-14-{uuid}.eml")
    );
    assert_eq!(
        export::eml_path(SHA_C, Some("garbage"), Some("2024-02-29T00:00:00Z"), 0),
        format!("eml/2024-02-29-{uuid}.eml")
    );
    assert_eq!(
        export::eml_path(SHA_C, None, None, 1_796_083_200_000),
        format!("eml/2026-12-01-{uuid}.eml")
    );
    let mail = export::name_mail(SHA_C, 42, Some("Fri, 14 Mar 2025 10:00:00 +0000"), None);
    assert_eq!(mail.origin, Origin::Mail);
    assert_eq!(mail.content_type, "message/rfc822");
    assert_eq!(mail.r2_key, pigeon_ingest::blob_key(SHA_C));
    assert!(mail.fixed);
}

/// Every original path is one index row, its duplicates included; CSV fields are quoted;
/// a zip written as its members shows `unpacked`; the objects carry their type, a download
/// name, their SHA-256, private and encrypted; large copies go part by part.
#[test]
fn data_export_index_rows_headers_and_large_ranges() {
    let row = IndexRow {
        backup_path: "pdf/Report, final.pdf".into(),
        sha256: SHA_A.into(),
        size: 10,
        content_type: "application/pdf".into(),
        account: "00000000000000000000000000000001".into(),
        bucket: "example-source-bucket".into(),
        original_path: "example/takeout-2025-12-29/Report, \"final\".pdf".into(),
        member_path: String::new(),
        modified: "2025-03-14T10:00:00Z".into(),
        primary: true,
        state: "copied".into(),
    };
    assert_eq!(
        row.csv(),
        format!(
            "\"pdf/Report, final.pdf\",{SHA_A},10,application/pdf,\
             00000000000000000000000000000001,example-source-bucket,\
             \"example/takeout-2025-12-29/Report, \"\"final\"\".pdf\",,2025-03-14T10:00:00Z,true,copied\n"
        )
    );
    assert_eq!(export::CSV_HEADER.trim_end().split(',').count(), 11);
    let line: IndexRow = serde_json::from_str(row.json().trim_end()).unwrap();
    assert_eq!(line, row);
    assert!(!row.json().contains("member_path"));

    assert_eq!(
        IndexRow::shown_state("upload", Some("copied"), Some("file")),
        "copied"
    );
    assert_eq!(
        IndexRow::shown_state("upload", Some("skipped"), Some("unpacked")),
        "unpacked"
    );
    assert_eq!(IndexRow::shown_state("not_kept", None, None), "unpacked");
    assert_eq!(
        IndexRow::shown_state("duplicate", None, None),
        "not_exported"
    );
    assert_eq!(
        export::sums_line(SHA_A, "pdf/Report.pdf"),
        format!("{SHA_A}  pdf/Report.pdf\n")
    );
    assert_eq!(IndexFile::Csv.next(), Some(IndexFile::Jsonl));
    assert_eq!(IndexFile::Jsonl.next(), Some(IndexFile::Sums));
    assert_eq!(IndexFile::Sums.next(), None);
    assert_eq!(IndexFile::Sums.path(), "SHA256SUMS");
    let readme = export::readme(3, 5);
    assert!(readme.contains("(3 files)") && readme.contains("(5 rows)"));
    assert!(readme.contains("sha256sum -c SHA256SUMS"));

    let headers = export::object_headers(
        "image/jpeg",
        "jpg/Été \"1\".jpg",
        SHA_A,
        Some("2025-03-14T10:00:00Z"),
    );
    let get = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("content-type"), Some("image/jpeg"));
    assert_eq!(
        get("content-disposition"),
        Some("attachment; filename=\"_t_ _1_.jpg\"; filename*=UTF-8''%C3%89t%C3%A9%20%221%22.jpg")
    );
    assert_eq!(get("x-amz-meta-sha256"), Some(SHA_A));
    assert_eq!(get("x-amz-acl"), Some("private"));
    assert_eq!(get("x-amz-server-side-encryption"), Some("AES256"));
    assert_eq!(get("x-amz-meta-modified"), Some("2025-03-14T10:00:00Z"));
    let bare = export::object_headers("text/plain", "txt/a.txt", SHA_A, Some("not ascii é"));
    assert!(!bare.iter().any(|(n, _)| n == "x-amz-meta-modified"));

    let mut large = Large {
        sha256: SHA_A.into(),
        path: "mov/clip.mov".into(),
        r2_key: format!("blobs/sha256/{SHA_A}"),
        size: export::PART_BYTES * 2 + 5,
        content_type: "video/quicktime".into(),
        modified: None,
        from_backup: false,
        upload_id: None,
        etags: Vec::new(),
        digest: Default::default(),
        native: false,
        file_id: None,
        part_sha1s: Vec::new(),
        deferrals: 0,
        chain: 0,
    };
    assert_eq!(large.parts(), 3);
    assert_eq!(large.next_range(), Some((0, export::PART_BYTES)));
    large.etags = vec!["a".into(), "b".into()];
    assert_eq!(large.next_range(), Some((export::PART_BYTES * 2, 5)));
    large.etags.push("c".into());
    assert_eq!(large.next_range(), None);
    // A step goes round the queue unchanged.
    let step = export::Step::Large(Box::new(large));
    let text = serde_json::to_string(&step).unwrap();
    assert_eq!(serde_json::from_str::<export::Step>(&text).unwrap(), step);
    assert_eq!(
        export::progress_key("tenant-a", "0123456789abcdef"),
        "audit/v1/instances/tenant-a/export/0123456789abcdef/progress.json"
    );
}

/// What the store has once the backup was planned and applied.
fn ready() -> SeenData {
    SeenData {
        bucket_exists: true,
        database: Some("db".into()),
        catalog: Some("catalog".into()),
        bound_catalog: Some("catalog".into()),
        worker_exists: true,
        artifact: Some("artifact".into()),
        queues: vec![
            "tenant-a-data-backup-dlq".into(),
            "tenant-a-data-backup".into(),
        ],
        backup_consumers: vec![QueueConsumer::worker("tenant-a-data")],
        notification: true,
        backup_key: true,
        ..SeenData::default()
    }
}

/// The ledger of `instance` planned and applied once.
fn deployed(instance: &Instance, seen: &SeenData) -> Ledger {
    let mut ledger = Ledger {
        buckets: vec!["tenant-a-data".into()],
        databases: vec!["tenant-a-data".into(), "tenant-a-data-catalog".into()],
        queues: vec![
            "tenant-a-data-backup-dlq".into(),
            "tenant-a-data-backup".into(),
        ],
        ..Ledger::default()
    };
    let first = SeenData {
        worker_exists: false,
        ..seen.clone()
    };
    for step in data_plan::data_steps(instance, &first, &ledger.clone(), None)
        .iter()
        .filter(|s| s.changes())
    {
        plan::record(&mut ledger, step);
    }
    ledger
}

fn upload(steps: &[Step]) -> Option<&Step> {
    steps
        .iter()
        .find(|s| matches!(s, Step::UploadDataWorker { .. }))
}

/// `data.export` needs another bucket than the backup's, a backblazeb2 endpoint in its region and
/// the Jobs audit; its generation follows its bucket, mode and round; an approved one changes
/// the Data Worker's digest, so the plan's passkey approves it, and binds `EXPORT` and its key;
/// the start tool refuses a run already going and the status names no file.
#[test]
fn data_export_record_plan_binding_and_tools() {
    // The record.
    let dry = record(Some(export_value("dry_run", 0)));
    assert_eq!(
        data_store::own_field_problems(&dry)
            .into_iter()
            .filter(|(f, _)| *f == "export")
            .collect::<Vec<_>>(),
        Vec::<(&str, String)>::new()
    );
    let mut same_bucket = export_value("run", 0);
    same_bucket["bucket"] = json!("example-backup-bucket");
    let mut wrong_endpoint = export_value("run", 0);
    wrong_endpoint["endpoint"] = json!("https://s3.eu-central-003.backblazeb2.com");
    for bad in [same_bucket, wrong_endpoint] {
        let problems = data_store::own_field_problems(&record(Some(bad)));
        assert!(problems.iter().any(|(f, _)| *f == "export"), "{problems:?}");
    }
    // No backup is needed (`data_export_runs_without_a_backup`), but the Jobs audit is.
    let mut no_audit = serde_json::to_value(record(Some(export_value("run", 0)))).unwrap();
    no_audit.as_object_mut().unwrap().remove("jobs");
    let no_audit: Instance = serde_json::from_value(no_audit).unwrap();
    assert!(
        data_store::own_field_problems(&no_audit)
            .iter()
            .any(|(f, m)| *f == "export" && m.contains("Jobs audit"))
    );
    let slot = data_store::export_slot(&dry);
    assert_eq!(slot, "DATA_B2X_TENANT_A_DATA");
    assert_ne!(slot, data_store::b2_slot(&dry));

    // The binding and its generation.
    let binding = data_store::export_binding(&dry).unwrap();
    assert_eq!(binding.mode, Mode::DryRun);
    assert!(export::valid_generation(&binding.generation));
    assert_eq!(
        binding,
        Binding::new(
            "example-export-bucket",
            ENDPOINT,
            "ca-east-006",
            Mode::DryRun,
            0
        )
    );
    let run = data_store::export_binding(&record(Some(export_value("run", 0)))).unwrap();
    let again = data_store::export_binding(&record(Some(export_value("run", 1)))).unwrap();
    assert_ne!(binding.generation, run.generation);
    assert_ne!(run.generation, again.generation);
    assert_eq!(
        Binding::parse(&serde_json::to_string(&binding).unwrap()),
        Some(binding.clone())
    );
    assert_eq!(
        Binding::parse(
            r#"{"bucket":"b","endpoint":"e","region":"r","mode":"run","generation":"nothex"}"#
        ),
        None
    );

    // The plan: the export rides on the upload, and changes its digest.
    let plain = record(None);
    let seen = ready();
    let ledger = deployed(&plain, &seen);
    let plain_module = ledger
        .workers
        .iter()
        .find(|(n, _)| n == "tenant-a-data")
        .map(|(_, d)| d.clone())
        .unwrap();
    // Without an export, the applied Worker stands as it is.
    let before = data_plan::data_steps(&plain, &seen, &ledger, None);
    assert!(
        upload(&before).is_none_or(|s| matches!(s,
            Step::UploadDataWorker { module, export: None, .. } if *module == plain_module)),
        "{before:#?}"
    );
    let steps = data_plan::data_steps(&dry, &seen, &ledger, None);
    let Some(Step::UploadDataWorker {
        module,
        export: Some(bound),
        ..
    }) = upload(&steps)
    else {
        panic!("{steps:#?}")
    };
    assert_ne!(*module, plain_module);
    assert_eq!(**bound, binding);
    assert!(!steps.iter().any(Step::stops), "{steps:#?}");
    let run_steps =
        data_plan::data_steps(&record(Some(export_value("run", 0))), &seen, &ledger, None);
    let Some(Step::UploadDataWorker {
        module: run_module, ..
    }) = upload(&run_steps)
    else {
        panic!("{run_steps:#?}")
    };
    assert_ne!(run_module, module);

    // The Worker's bindings: the export's text and its key, replaced, never doubled.
    let mut metadata = json!({"bindings": [{"type": "plain_text", "name": "OTHER", "text": "x"}]});
    for _ in 0..2 {
        data_plan::bind_export(&mut metadata, Some(&binding), "store-id", &slot);
    }
    let bindings = metadata["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 3, "{bindings:#?}");
    let text = bindings
        .iter()
        .find(|b| b["name"] == export::BINDING)
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert_eq!(Binding::parse(text), Some(binding.clone()));
    assert!(bindings.iter().any(|b| b["name"] == export::KEYS_BINDING
        && b["secret_name"] == slot.as_str()
        && b["store_id"] == "store-id"));
    data_plan::bind_export(&mut metadata, None, "store-id", &slot);
    assert_eq!(metadata["bindings"].as_array().unwrap().len(), 1);

    // The first step, as the backup queue carries it.
    let message = data_export::first_step("backup-gen", &binding.generation);
    let value = serde_json::to_value(&message).unwrap();
    assert_eq!(value["pigeon_backup"], "export");
    assert_eq!(value["export"], binding.generation.as_str());
    assert_eq!(value["step"]["step"], "name");
    let back: Message = serde_json::from_value(value).unwrap();
    assert_eq!(back.generation(), "backup-gen");

    // Starting: refused without an export, and while the same run is going.
    const NOW: u64 = 1_796_083_200_000;
    const HOUR: u64 = 3_600_000;
    assert!(data_export::start_refusal(&plain, None, None, false, NOW).is_some());
    assert_eq!(
        data_export::start_refusal(&dry, None, None, false, NOW),
        None
    );
    let started = Run {
        generation: binding.generation.clone(),
        mode: "dry_run".into(),
        started_ms: NOW - 2 * HOUR,
    };
    let moving = Progress {
        generation: binding.generation.clone(),
        phase: "naming".into(),
        pages: 3,
        updated_ms: NOW - HOUR,
    };
    assert!(data_export::start_refusal(&dry, Some(&started), Some(&moving), false, NOW).is_some());
    assert!(data_export::start_refusal(&dry, Some(&started), Some(&moving), true, NOW).is_some());
    assert_eq!(
        data_export::start_refusal(
            &dry,
            Some(&started),
            Some(&moving),
            true,
            NOW + 2 * data_export::STALE_MS
        ),
        None
    );
    let finished = Progress {
        phase: "finished".into(),
        ..moving.clone()
    };
    assert_eq!(
        data_export::start_refusal(&dry, Some(&started), Some(&finished), false, NOW),
        None
    );
    // Another generation's run does not hold this one back.
    let older = Run {
        generation: run.generation.clone(),
        ..started.clone()
    };
    assert_eq!(
        data_export::start_refusal(&dry, Some(&older), None, false, NOW),
        None
    );

    // Resuming: only the current run's copy, once it has not moved for two hours.
    let copying = Progress {
        phase: "copying".into(),
        updated_ms: NOW - 3 * HOUR,
        ..moving.clone()
    };
    assert!(data_export::stalled(Some(&copying), NOW));
    assert!(!data_export::stalled(Some(&copying), NOW - 2 * HOUR));
    assert!(
        !data_export::stalled(Some(&moving), NOW + 9 * HOUR),
        "naming is not a copy"
    );
    assert_eq!(
        data_export::resume_refusal(&dry, Some(&started), Some(&copying), NOW),
        None
    );
    assert!(
        data_export::resume_refusal(&dry, Some(&started), Some(&copying), NOW - 2 * HOUR).is_some()
    );
    assert!(
        data_export::resume_refusal(&dry, Some(&started), Some(&moving), NOW + 9 * HOUR).is_some()
    );
    assert!(data_export::resume_refusal(&dry, Some(&started), Some(&finished), NOW).is_some());
    assert!(data_export::resume_refusal(&dry, None, Some(&copying), NOW).is_some());
    assert!(data_export::resume_refusal(&dry, Some(&older), Some(&copying), NOW).is_some());
    assert!(data_export::resume_refusal(&plain, Some(&started), Some(&copying), NOW).is_some());
    let resumed = data_export::resume_messages(
        "backup-gen",
        &binding.generation,
        "copying",
        &[(3, 502_595)],
    );
    let value = serde_json::to_value(&resumed[0]).unwrap();
    assert_eq!(value["pigeon_backup"], "export");
    assert_eq!(value["generation"], "backup-gen");
    assert_eq!(value["export"], binding.generation.as_str());
    assert_eq!(
        value["step"],
        serde_json::json!({"step": "copy", "after_seq": 502_595, "page": 0, "lane": 3})
    );
    assert!(data_export::stalled_note(5).contains("resume: true"));

    // The status: counts only.
    let mut report = Report {
        schema_version: 1,
        instance: "tenant-a".into(),
        generation: binding.generation.clone(),
        mode: "dry_run".into(),
        finished_ms: NOW,
        objects: Tally {
            objects: 4,
            bytes: 40,
        },
        index_rows: 6,
        ..Report::default()
    };
    report.by_state.insert(
        export::state::MISSING.into(),
        Tally {
            objects: 1,
            bytes: 10,
        },
    );
    let answer = data_export::status_answer(&dry, Some(&started), Some(&finished), Some(&report));
    assert_eq!(answer["export"]["generation"], binding.generation.as_str());
    assert_eq!(answer["export"]["bucket"], "example-export-bucket");
    assert_eq!(answer["slot"], slot.as_str());
    assert_eq!(answer["progress"]["phase"], "finished");
    assert_eq!(answer["report"]["objects"]["objects"], 4);
    let notes = answer["notes"].to_string();
    assert!(notes.contains("Dry run finished"), "{notes}");
    assert!(notes.contains("failed or are missing"), "{notes}");
    let text = answer.to_string();
    assert!(!text.contains(".pdf") && !text.contains("eml/"), "{text}");
    // Another generation's progress is not this run's.
    let stale = data_export::status_answer(&dry, Some(&older), None, None);
    assert!(stale["run"].is_null());
    assert!(stale["notes"].to_string().contains("Not started"));
}

/// `record` without its `data.backup`.
fn without_backup(record: &Instance) -> Instance {
    let mut v = serde_json::to_value(record).unwrap();
    v["data"].as_object_mut().unwrap().remove("backup");
    serde_json::from_value(v).unwrap()
}

/// An export needs no backup: the record has no export problem, the backup queue's generation
/// is the backup's when there is one and the export's own otherwise, the Worker binds the
/// queue, and the plan keeps the queues and their consumer but adds no bucket notification or
/// inventory. A record with both plans as it did.
#[test]
fn data_export_runs_without_a_backup() {
    let both = record(Some(export_value("run", 0)));
    let alone = without_backup(&both);
    let neither = without_backup(&record(None));
    assert!(data_store::backup(&alone).is_none());
    assert_eq!(
        data_store::own_field_problems(&alone),
        Vec::<(&str, String)>::new()
    );
    assert_eq!(
        data_store::export_audit_bucket(&alone),
        Some("tenant-a-jobs-audit")
    );
    assert_eq!(data_store::backup_audit_bucket(&alone), None);
    assert_eq!(
        data_export::start_refusal(&alone, None, None, false, 0),
        None
    );
    // The planner reads the queues, and asks for their scopes and the Secrets Store (the
    // export's key), for an export alone as for a backup: else the queues read as absent.
    assert!(data_store::queued(&both) && data_store::queued(&alone));
    assert!(!data_store::queued(&neither));
    let scopes = |r| -> Vec<&str> {
        pigeon_capabilities::linked::needed_scopes(r)
            .iter()
            .map(|c| c.capability)
            .collect()
    };
    for scope in [data_store::BACKUP_SCOPES, "secrets"] {
        assert!(scopes(&alone).contains(&scope), "{scope}");
        assert!(scopes(&both).contains(&scope), "{scope}");
    }
    assert!(!scopes(&neither).contains(&data_store::BACKUP_SCOPES));

    // The queue's generation.
    for rescan in [0, 2] {
        assert_eq!(
            data_plan::queue_generation_at(&both, rescan),
            data_plan::backup_generation_at(&both, rescan)
        );
    }
    let own = data_plan::queue_generation_at(&alone, 0).unwrap();
    assert_eq!(
        data_plan::queue_generation_at(&alone, 3).as_deref(),
        Some(own.as_str())
    );
    assert_ne!(
        Some(own.as_str()),
        data_plan::backup_generation_at(&both, 0).as_deref()
    );
    let next = without_backup(&record(Some(export_value("run", 1))));
    assert_ne!(data_plan::queue_generation_at(&next, 0), Some(own.clone()));
    assert_eq!(data_plan::queue_generation_at(&neither, 0), None);

    // The Worker's bindings: the queue and its generation, no backup audit requirement.
    let mut metadata = json!({"bindings": []});
    data_plan::bind_backup_audit(&mut metadata, &alone);
    data_plan::bind_backup_inventory(&mut metadata, &alone, Some(&own));
    let bindings = metadata["bindings"].as_array().unwrap();
    assert!(
        bindings
            .iter()
            .any(|b| b["name"] == "BACKUP_QUEUE" && b["queue_name"] == "tenant-a-data-backup")
    );
    assert!(
        bindings
            .iter()
            .any(|b| b["name"] == "BACKUP_GENERATION" && b["text"] == own.as_str())
    );
    assert!(
        !bindings
            .iter()
            .any(|b| b["name"] == "BACKUP_AUDIT_REQUIRED")
    );
    let mut metadata = json!({"bindings": []});
    data_plan::bind_backup_inventory(&mut metadata, &neither, Some(&own));
    assert_eq!(metadata["bindings"], json!([]));

    // The plan from nothing: the queues and their consumer, and no backup work.
    let fresh = SeenData {
        bucket_exists: true,
        artifact: Some("artifact".into()),
        ..SeenData::default()
    };
    let steps = data_plan::data_steps(&alone, &fresh, &Ledger::default(), None);
    for q in ["tenant-a-data-backup-dlq", "tenant-a-data-backup"] {
        assert!(
            steps
                .iter()
                .any(|s| matches!(s, Step::CreateQueue { name, .. } if name == q)),
            "{steps:#?}"
        );
    }
    assert!(
        steps.iter().any(
            |s| matches!(s, Step::ConfigureBackupConsumer { worker, .. } if worker == "tenant-a-data")
        ),
        "{steps:#?}"
    );
    assert!(
        !steps.iter().any(|s| matches!(
            s,
            Step::AddBucketNotification { .. } | Step::QueueBackupInventory { .. }
        )),
        "{steps:#?}"
    );
    let none = data_plan::data_steps(&neither, &fresh, &Ledger::default(), None);
    assert!(
        !none.iter().any(|s| matches!(
            s,
            Step::CreateQueue { .. } | Step::ConfigureBackupConsumer { .. }
        )),
        "{none:#?}"
    );

    // Removing the backup from a deployed store with an export: the queues and the consumer
    // stay, and the Worker is uploaded again without the backup.
    let seen = ready();
    let ledger = deployed(&both, &seen);
    let again = data_plan::data_steps(&both, &seen, &ledger, None);
    // (The fixture's D1 migrations aside: `ready` records none applied.)
    assert!(
        !again
            .iter()
            .any(|s| s.changes() && !matches!(s, Step::Migrate { .. })),
        "{again:#?}"
    );
    let steps = data_plan::data_steps(&alone, &seen, &ledger, None);
    assert!(
        steps
            .iter()
            .any(|s| matches!(s, Step::Ok { what, .. } if what == "backup consumer")),
        "{steps:#?}"
    );
    assert!(
        !steps.iter().any(|s| matches!(
            s,
            Step::CreateQueue { .. }
                | Step::ConfigureBackupConsumer { .. }
                | Step::AddBucketNotification { .. }
                | Step::QueueBackupInventory { .. }
        )),
        "{steps:#?}"
    );
    assert!(
        matches!(
            upload(&steps),
            Some(Step::UploadDataWorker {
                backup: None,
                export: Some(_),
                ..
            })
        ),
        "{steps:#?}"
    );
}

/// One delivery of a copy lane's page, against the store, as the Data Worker runs it: read the
/// page, copy its wanted rows (here: mark them copied, counting each copy), move the lane's
/// cursor and answer the next page, or finish the lane and answer whether it claimed the index.
enum Delivered {
    Next(i64),
    Dropped,
    Finished { claimed: bool },
}

fn deliver(
    db: &rusqlite::Connection,
    lane: u32,
    after_seq: i64,
    copies: &mut std::collections::BTreeMap<i64, u32>,
) -> Delivered {
    deliver_in(db, export::COPY_LANES, lane, after_seq, copies)
}

/// [`deliver`], by a Worker that copies in `lanes` lanes.
fn deliver_in(
    db: &rusqlite::Connection,
    lanes: u32,
    lane: u32,
    after_seq: i64,
    copies: &mut std::collections::BTreeMap<i64, u32>,
) -> Delivered {
    let mut read = db.prepare(export::SELECT_LANE).unwrap();
    let rows: Vec<(i64, u64, String)> = read
        .query_map(
            rusqlite::params![after_seq, export::COPY_PAGE, lanes, lane],
            |r| Ok((r.get(0)?, r.get::<_, i64>(4)? as u64, r.get(7)?)),
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    if rows.is_empty() {
        db.execute(export::FINISH_LANE, rusqlite::params![lane, after_seq])
            .unwrap();
        let claimed = db
            .prepare(export::CLAIM_INDEX)
            .unwrap()
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .count()
            > 0;
        return Delivered::Finished { claimed };
    }
    let sizes: Vec<u64> = rows.iter().map(|r| r.1).collect();
    let page = &rows[..export::lane_page(&sizes)];
    for (seq, _, state) in page {
        if export::copy_wanted(state) {
            *copies.entry(*seq).or_default() += 1;
            db.execute(
                "UPDATE export_objects SET state = 'copied' WHERE seq = ?1",
                [seq],
            )
            .unwrap();
        }
    }
    let last = page.last().unwrap().0;
    let moved = db
        .prepare(export::ADVANCE_LANE)
        .unwrap()
        .query_map(rusqlite::params![lane, after_seq, last], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
        .count();
    if moved > 0 {
        Delivered::Next(last)
    } else {
        Delivered::Dropped
    }
}

/// The copy runs in lanes side by side (docs/plans/data-export.md): a fan-out makes each lane
/// once, however often it comes; each lane copies its own rows in pages fixed by `seq` and
/// size; a page delivered twice copies nothing twice and never forks its lane; every row is
/// copied once; and only the last lane to finish claims the index, once. A step queued by the
/// Worker before lanes (no `lane`) still reads, and fans out from where it stood.
#[test]
fn data_export_copy_lanes_copy_every_row_once_and_claim_the_index_once() {
    use std::collections::BTreeMap;
    // Pages: by count, and by bytes over the small objects only, whatever their state.
    assert_eq!(export::lane_page(&[1, 2, 3]), 3);
    // 16 MiB objects: four reach the page's 64 MiB.
    let big = export::SINGLE_MAX;
    assert_eq!(export::lane_page(&[big, big, big, big, big, big]), 4);
    assert_eq!(
        export::lane_page(&[export::SINGLE_MAX + 1, export::SINGLE_MAX + 1, 1]),
        3
    );
    assert!(export::copy_wanted(export::state::NAMED));
    assert!(export::copy_wanted(export::state::FAILED));
    assert!(export::copy_wanted(export::state::MISSING));
    assert!(!export::copy_wanted(export::state::COPIED));
    assert!(!export::copy_wanted(export::state::QUEUED));
    assert!(!export::copy_wanted(export::state::SKIPPED));

    // An earlier Worker's step reads as the fan-out; a lane's step keeps its lane.
    let legacy: export::Step =
        serde_json::from_value(json!({"step": "copy", "after_seq": 2976, "page": 62})).unwrap();
    assert_eq!(
        legacy,
        export::Step::Copy {
            after_seq: 2976,
            page: 62,
            lane: None
        }
    );
    let lane_step = export::Step::Copy {
        after_seq: 10,
        page: 3,
        lane: Some(5),
    };
    let text = serde_json::to_string(&lane_step).unwrap();
    assert_eq!(
        serde_json::from_str::<export::Step>(&text).unwrap(),
        lane_step
    );
    assert!(!serde_json::to_string(&legacy).unwrap().contains("lane"));

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(export::SCHEMA).unwrap();
    db.execute_batch(export::LANES_SCHEMA).unwrap();
    db.execute_batch(export::SAMPLES_SCHEMA).unwrap();
    let ids: Vec<&str> = pigeon_ingest::datastore::MIGRATIONS
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        &ids[ids.len() - 4..],
        [
            export::MIGRATION,
            export::LANES_MIGRATION,
            export::SAMPLES_MIGRATION,
            export::LARGE_MIGRATION
        ]
    );
    // 500 rows; the first 100 copied before the lanes (the earlier Worker's single chain),
    // one queued large copy and one unpacked zip among the rest.
    for seq in 1..=500_i64 {
        let state = match seq {
            1..=100 => "copied",
            250 => "queued",
            300 => "skipped",
            _ => "named",
        };
        db.execute(
            "INSERT INTO export_objects (sha256, seq, path, path_key, folder, r2_key, size, \
             content_type, origin, renamed, ext_added, state) \
             VALUES (?1, ?2, ?3, ?3, 'pdf', 'k', 10, 'application/pdf', 'file', 0, 0, ?4)",
            rusqlite::params![format!("{seq:064}"), seq, format!("pdf/{seq}.pdf"), state],
        )
        .unwrap();
    }

    // The fan-out, from where the single chain stood; delivered twice, it makes each lane once.
    let fan_out = |db: &rusqlite::Connection, after: i64| -> Vec<u32> {
        (0..export::COPY_LANES)
            .filter(|lane| {
                db.prepare(export::FAN_OUT_LANE)
                    .unwrap()
                    .query_map(rusqlite::params![lane, after], |r| r.get::<_, i64>(0))
                    .unwrap()
                    .count()
                    > 0
            })
            .collect()
    };
    let lanes = fan_out(&db, 100);
    assert_eq!(lanes, (0..export::COPY_LANES).collect::<Vec<_>>());
    assert!(fan_out(&db, 100).is_empty());

    // Every lane runs, its deliveries interleaved with the others', each page delivered twice
    // (the second a stale copy) and some after the lane moved on.
    let mut copies: BTreeMap<i64, u32> = BTreeMap::new();
    let mut cursors: Vec<(u32, i64)> = lanes.iter().map(|l| (*l, 100)).collect();
    let mut claims = 0;
    let mut finished = 0;
    let mut rounds = 0;
    while !cursors.is_empty() {
        rounds += 1;
        assert!(rounds < 1_000, "the lanes never finish");
        let mut next = Vec::new();
        for (lane, after) in cursors {
            let first = deliver(&db, lane, after, &mut copies);
            // The same message again: it copies nothing more and queues nothing more.
            let again = deliver(&db, lane, after, &mut copies);
            match first {
                Delivered::Next(last) => {
                    assert!(last > after);
                    assert!(
                        matches!(again, Delivered::Next(l) if l == last),
                        "a page delivered again resumes the same lane, never a fork"
                    );
                    next.push((lane, last));
                }
                Delivered::Finished { claimed } => {
                    finished += 1;
                    claims += usize::from(claimed);
                    assert!(
                        matches!(again, Delivered::Finished { claimed: false }),
                        "the index is claimed once"
                    );
                }
                Delivered::Dropped => panic!("a lane's own message was dropped"),
            }
        }
        cursors = next;
    }
    assert_eq!(finished, export::COPY_LANES as usize);
    assert_eq!(claims, 1);
    // Every named row copied exactly once; nothing before the fan-out, nothing queued or
    // skipped, copied again.
    let wanted: Vec<i64> = (101..=500).filter(|s| *s != 250 && *s != 300).collect();
    assert_eq!(copies.keys().copied().collect::<Vec<_>>(), wanted);
    assert!(copies.values().all(|n| *n == 1), "{copies:?}");
    // A stale message for a lane that moved on queues nothing.
    assert!(matches!(
        deliver(&db, 0, 100, &mut BTreeMap::new()),
        Delivered::Dropped | Delivered::Finished { claimed: false }
    ));

    // A new run resets the lanes, and a large copy left queued is copied again.
    for sql in export::RESET_LANES {
        db.execute(sql, []).unwrap();
    }
    let left: i64 = db
        .query_row("SELECT COUNT(*) FROM export_lanes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
    let queued: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM export_objects WHERE state = 'queued'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(queued, 0);
}

#[test]
fn data_export_failure_reasons_keep_the_status_and_code_b2_gave() {
    use pigeon_ingest::audit::{FailureCategory, FailureReason};
    use pigeon_ingest::backup_upload::b2_failure;
    use pigeon_ingest::export::{ABSENT_AFTER_PUT, failure_reason};

    let body =
        "<Error><Code>AccessDenied</Code><Message>bucket example-export-bucket</Message></Error>";
    assert_eq!(
        failure_reason(&b2_failure(403, body)),
        "b2_refused:403:AccessDenied"
    );
    assert_eq!(
        failure_reason(&b2_failure(400, "not xml")),
        "b2_refused:400"
    );
    assert_eq!(
        failure_reason(&FailureReason::new(FailureCategory::B2Refused)),
        "b2_refused"
    );
    let odd = FailureReason {
        category: FailureCategory::B2Refused,
        status: Some(403),
        code: Some("a name/with spaces".into()),
    };
    assert_eq!(failure_reason(&odd), "b2_refused:403");
    assert_ne!(ABSENT_AFTER_PUT, "b2_refused");
}

#[test]
fn data_export_failure_keys_name_the_stage_interface_and_name_traits_never_the_name() {
    use pigeon_ingest::backup_upload::b2_failure;
    use pigeon_ingest::export::{failure_key, name_traits, stage, via};

    assert_eq!(name_traits("jpg/IMG_0001.jpg"), "plain");
    assert_eq!(name_traits("pdf/My Report.pdf"), "space");
    assert_eq!(name_traits("jpg/photo (1).jpg"), "space+punct");
    assert_eq!(name_traits("docx/Résumé.docx"), "non_ascii");
    // "e" followed by a combining acute accent: how macOS stores it.
    assert_eq!(
        name_traits("docx/Re\u{301}sume.docx"),
        "non_ascii+decomposed"
    );
    assert_eq!(name_traits(&format!("txt/{}.txt", "a".repeat(160))), "long");
    let body = "<Error><Code>SignatureDoesNotMatch</Code><Message>x</Message></Error>";
    let key = failure_key(
        stage::CHECK,
        via::S3,
        &b2_failure(403, body),
        "jpg/photo (1).jpg",
    );
    assert_eq!(
        key,
        "check:s3:b2_refused:403:SignatureDoesNotMatch|space+punct"
    );
    assert!(!key.contains("photo"));
}

#[test]
fn data_export_signs_header_values_with_runs_of_spaces_collapsed() {
    use pigeon_core::s3::{self, Endpoint, Keys};

    let keys = Keys {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
    };
    let b2 = Endpoint {
        base: ENDPOINT.into(),
        region: "ca-east-006".into(),
    };
    let date = "20261201T000000Z";
    let path = s3::object_path("example-export-bucket", "Documents/report.pdf");
    let sign = |headers: &[(String, String)]| {
        s3::sign("PUT", &b2, &path, &[], headers, SHA_A, &keys, date)
    };
    let header = |signed: &[(String, String)], name: &str| {
        signed
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap()
    };

    // SigV4's canonical value: trimmed, and every run of spaces inside it one space.
    assert_eq!(
        s3::canonical_header_value("  attachment;  filename=\"a   b.pdf\"  "),
        "attachment; filename=\"a b.pdf\""
    );
    assert_eq!(s3::canonical_header_value("AES256"), "AES256");
    assert_eq!(s3::canonical_header_value("   "), "");

    // A file name with runs of spaces: the value sent is the one signed, and it signs as the
    // collapsed value does.
    let spaced = export::object_headers("application/pdf", "Documents/a   b  c.pdf", SHA_A, None);
    let sent = sign(&spaced);
    let disposition = header(&sent, "content-disposition");
    assert!(
        disposition.starts_with("attachment; filename=\"a b c.pdf\";"),
        "{disposition}"
    );
    assert!(!disposition.contains("  "));
    // The real name survives in the encoded form.
    assert!(
        disposition.ends_with("filename*=UTF-8''a%20%20%20b%20%20c.pdf"),
        "{disposition}"
    );
    let collapsed: Vec<(String, String)> = spaced
        .iter()
        .map(|(k, v)| (k.clone(), s3::canonical_header_value(v)))
        .collect();
    assert_eq!(
        header(&sent, "authorization"),
        header(&sign(&collapsed), "authorization")
    );

    // The backup's headers have no runs of spaces: they are sent as given and sign exactly as
    // before the change (the signature pinned from the trim-only signer).
    let backup = pigeon_ingest::backup_upload::put_headers("ingest/runs/a1/file", SHA_A, b"body");
    let signed = sign(&backup);
    for (k, v) in &backup {
        assert_eq!(&header(&signed, k), v);
    }
    assert_eq!(
        header(&signed, "authorization"),
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261201/ca-east-006/s3/aws4_request,\
SignedHeaders=content-md5;host;x-amz-acl;x-amz-content-sha256;x-amz-date;\
x-amz-meta-pigeon-r2-key;x-amz-meta-sha256;x-amz-server-side-encryption,\
Signature=fd188a5c7a9234b19d7891b6273af0e6c07ed7ca88b9f4c490a5d528f0655e73"
    );
}

#[test]
fn data_export_retries_transient_b2_refusals_later_each_time() {
    use pigeon_ingest::audit::FailureCategory;
    use pigeon_ingest::backup_upload::b2_failure;

    // A 400 whose body arrived short or too slowly is B2 being unavailable: retried.
    for code in ["IncompleteBody", "RequestTimeout"] {
        let reason = b2_failure(400, &format!("<Error><Code>{code}</Code></Error>"));
        assert_eq!(reason.category, FailureCategory::B2Unavailable, "{code}");
        assert_eq!(reason.status, Some(400));
        assert_eq!(reason.code.as_deref(), Some(code));
    }
    // Any other 400, or one without a code, stays refused; so does that code on a 403.
    for body in ["<Error><Code>InvalidRequest</Code></Error>", ""] {
        assert_eq!(b2_failure(400, body).category, FailureCategory::B2Refused);
    }
    assert_eq!(
        b2_failure(403, "<Error><Code>IncompleteBody</Code></Error>").category,
        FailureCategory::B2Refused
    );

    // A failed export step waits 30 s per delivery so far, at most 5 minutes.
    assert_eq!(export::retry_delay_seconds(0), 30);
    assert_eq!(export::retry_delay_seconds(1), 30);
    assert_eq!(export::retry_delay_seconds(2), 60);
    assert_eq!(export::retry_delay_seconds(6), 180);
    assert_eq!(export::retry_delay_seconds(10), 300);
    assert_eq!(export::retry_delay_seconds(u32::MAX), 300);

    // Eight lanes for a new run, two export steps of a batch at once.
    assert_eq!(export::COPY_LANES, 8);
    assert_eq!(export::BATCH_CONCURRENCY, 2);
}

#[test]
fn data_export_checks_by_a_one_byte_range_and_reads_the_total_size() {
    use pigeon_ingest::export::native::{content_range_total, ranged_size};

    assert_eq!(content_range_total("bytes 0-0/1234"), Some(1234));
    assert_eq!(content_range_total("bytes */0"), Some(0));
    assert_eq!(content_range_total("bytes 0-0/*"), None);
    assert_eq!(content_range_total("bytes 0-0"), None);
    assert_eq!(content_range_total("items 0-0/5"), None);
    assert_eq!(content_range_total("bytes 0-x/5"), None);
    // A 206 gives the total; a 200 (an empty object answers whole) its length.
    assert_eq!(ranged_size(206, Some("bytes 0-0/17"), Some(1)), Some(17));
    assert_eq!(ranged_size(206, None, Some(1)), None);
    assert_eq!(ranged_size(200, None, Some(0)), Some(0));
    assert_eq!(ranged_size(200, Some("bytes */0"), Some(0)), Some(0));
    assert_eq!(ranged_size(416, Some("bytes */0"), None), None);
}

#[test]
fn data_export_native_names_are_percent_encoded_and_keep_slashes() {
    use pigeon_ingest::export::native::{b2_url, encode};

    assert_eq!(encode("jpg/photo (1).jpg"), "jpg/photo%20%281%29.jpg");
    assert_eq!(encode("jpg/IMG_0001.jpg"), "jpg/IMG_0001.jpg");
    // "e" and a combining acute accent, as macOS stores it: its own bytes, not recomposed.
    assert_eq!(encode("docx/Re\u{301}sume.docx"), "docx/Re%CC%81sume.docx");
    assert_eq!(
        encode("docx/R\u{e9}sum\u{e9}.docx"),
        "docx/R%C3%A9sum%C3%A9.docx"
    );
    assert_eq!(encode("a+b&c=d~e"), "a%2Bb%26c%3Dd~e");
    assert!(b2_url("https://api000.backblazeb2.com"));
    assert!(b2_url(
        "https://pod-000-1000-00.backblaze.com/b2api/v4/b2_upload_file/x/y"
    ));
    assert!(!b2_url("http://api000.backblazeb2.com"));
    assert!(!b2_url("https://backblazeb2.com.example.test/"));
    assert!(!b2_url("https://api000.backblazeb2.com:8443/"));
}

#[test]
fn data_export_native_errors_keep_status_and_code_never_the_message() {
    use pigeon_ingest::audit::FailureCategory;
    use pigeon_ingest::export::native::native_failure;
    use pigeon_ingest::export::{failure_key, stage, via};

    let body = r#"{"status":403,"code":"unauthorized","message":"no access to jpg/photo (1).jpg"}"#;
    let reason = native_failure(403, body);
    assert_eq!(reason.category, FailureCategory::B2Refused);
    assert_eq!(reason.status, Some(403));
    assert_eq!(reason.code.as_deref(), Some("unauthorized"));
    let key = failure_key(stage::PUT, via::NATIVE, &reason, "jpg/photo (1).jpg");
    assert_eq!(key, "put:native:b2_refused:403:unauthorized|space+punct");
    assert!(!key.contains("photo") && !key.contains("access"));

    let busy = native_failure(
        503,
        r#"{"status":503,"code":"service_unavailable","message":"x"}"#,
    );
    assert_eq!(busy.category, FailureCategory::B2Unavailable);
    assert_eq!(
        native_failure(400, r#"{"code":"service_unavailable"}"#).category,
        FailureCategory::B2Unavailable
    );
    assert_eq!(
        native_failure(429, "").category,
        FailureCategory::B2Unavailable
    );
    assert_eq!(
        native_failure(408, "not json").category,
        FailureCategory::B2Unavailable
    );
    let odd = native_failure(400, r#"{"code":"bad name/with space","message":"m"}"#);
    assert_eq!((odd.status, odd.code), (Some(400), None));
}

#[test]
fn data_export_falls_back_to_the_native_api_on_a_403_an_absent_put_or_a_checks_invalid_request() {
    use pigeon_ingest::audit::{FailureCategory, FailureReason};
    use pigeon_ingest::backup_upload::b2_failure;
    use pigeon_ingest::export::native::{absent_after_put, falls_back};
    use pigeon_ingest::export::{failure_key, stage, via};

    // The HEAD's code-less 403, and a GET's with B2's code, at any stage.
    let signature = "<Error><Code>SignatureDoesNotMatch</Code></Error>";
    for at in [
        stage::CHECK,
        stage::PUT,
        stage::PART,
        stage::COMPLETE,
        stage::VERIFY,
    ] {
        assert!(falls_back(at, &b2_failure(403, "")));
        assert!(falls_back(at, &b2_failure(403, signature)));
    }
    assert!(falls_back(stage::VERIFY, &absent_after_put()));
    assert_eq!(
        failure_key(stage::VERIFY, via::S3, &absent_after_put(), "jpg/a.jpg"),
        "verify:s3:b2_refused:absent_after_put|plain"
    );
    // Round 3's refusal: a 400 InvalidRequest to the range GET (or the retention GET) of the
    // check before the put, or of the verify after it. A put B2 calls invalid stays failed.
    let invalid = "<Error><Code>InvalidRequest</Code><Message>m</Message></Error>";
    assert!(falls_back(stage::CHECK, &b2_failure(400, invalid)));
    assert!(falls_back(stage::VERIFY, &b2_failure(400, invalid)));
    for at in [stage::PUT, stage::PART, stage::COMPLETE] {
        assert!(!falls_back(at, &b2_failure(400, invalid)));
    }
    let other = "<Error><Code>InvalidArgument</Code></Error>";
    assert!(!falls_back(stage::CHECK, &b2_failure(400, other)));
    assert!(!falls_back(stage::CHECK, &b2_failure(400, "")));
    assert!(!falls_back(stage::CHECK, &b2_failure(404, "")));
    assert!(!falls_back(stage::CHECK, &b2_failure(503, "")));
    // A transient 400 is B2 being unavailable: retried, never sent native.
    let short = "<Error><Code>IncompleteBody</Code></Error>";
    assert!(!falls_back(stage::CHECK, &b2_failure(400, short)));
    for category in [
        FailureCategory::ExistingDiffers,
        FailureCategory::NoRetention,
        FailureCategory::ChecksumMismatch,
        FailureCategory::SourceChanged,
        FailureCategory::Config,
    ] {
        assert!(!falls_back(stage::CHECK, &FailureReason::new(category)));
    }
    let not_refused = FailureReason {
        category: FailureCategory::B2Unavailable,
        status: Some(403),
        code: None,
    };
    assert!(!falls_back(stage::CHECK, &not_refused));
}

#[test]
fn data_export_keeps_b2s_message_and_redacts_every_form_of_the_name() {
    use pigeon_ingest::backup_upload::error_message;
    use pigeon_ingest::export::native::native_message;
    use pigeon_ingest::export::{SAMPLE_MAX, redact_detail};

    let xml = "<Error><Code>InvalidRequest</Code><Message>Bad  &quot;x&quot;\n &amp; more\
               </Message></Error>";
    assert_eq!(error_message(xml).as_deref(), Some("Bad \"x\" & more"));
    assert_eq!(error_message("<Error><Code>X</Code></Error>"), None);
    assert_eq!(error_message("<Error><Message> </Message></Error>"), None);
    assert_eq!(
        native_message(r#"{"status":400,"code":"bad_request","message":"no\n such  file"}"#)
            .as_deref(),
        Some("no such file")
    );
    assert_eq!(native_message("not json"), None);
    assert_eq!(native_message(r#"{"code":"x"}"#), None);

    let path = "jpg/Summer trip/Beach day.jpg";
    let detail = "object GET: B2 refused the backup request (400): Invalid key \
                  jpg/Summer%20trip/Beach%20day.jpg, also Beach+day.jpg and Beach day and \
                  Summer trip and jpg/Summer trip/Beach day.jpg";
    let redacted = redact_detail(detail, path);
    assert!(!redacted.contains("Beach"), "{redacted}");
    assert!(!redacted.contains("Summer"), "{redacted}");
    assert!(redacted.starts_with("object GET: B2 refused the backup request (400): Invalid key "));
    assert!(redacted.contains("<name>"));
    // Short segments (`a`) are left alone, so a message's words survive.
    assert_eq!(
        redact_detail("retention GET: B2 refused (400): a request", "pdf/a.pdf"),
        "retention GET: B2 refused (400): a request"
    );
    assert_eq!(
        redact_detail(&"x".repeat(1000), "pdf/a.pdf")
            .chars()
            .count(),
        SAMPLE_MAX
    );
}

#[test]
fn data_export_keeps_one_sample_per_reason_and_reports_the_ones_still_failing() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(export::SCHEMA).unwrap();
    db.execute_batch(export::LANES_SCHEMA).unwrap();
    db.execute_batch(export::SAMPLES_SCHEMA).unwrap();
    let ids: Vec<&str> = pigeon_ingest::datastore::MIGRATIONS
        .iter()
        .map(|m| m.id)
        .collect();
    assert!(ids.contains(&export::SAMPLES_MIGRATION));
    for (seq, state, reason) in [
        (
            1,
            "failed",
            Some("check:s3:b2_refused:400:InvalidRequest|plain"),
        ),
        (
            2,
            "failed",
            Some("check:s3:b2_refused:400:InvalidRequest|plain"),
        ),
        (3, "copied", None),
    ] {
        db.execute(
            "INSERT INTO export_objects (sha256, seq, path, path_key, folder, r2_key, size, \
             content_type, origin, renamed, ext_added, state, reason) \
             VALUES (?1, ?2, ?1, ?1, 'pdf', ?1, 1, 'application/pdf', 'file', 0, 0, ?3, ?4)",
            rusqlite::params![format!("s{seq}"), seq, state, reason],
        )
        .unwrap();
    }
    let record = |reason: &str, detail: &str| {
        db.execute(export::RECORD_SAMPLE, rusqlite::params![reason, detail])
            .unwrap();
    };
    record("check:s3:b2_refused:400:InvalidRequest|plain", "first");
    record("check:s3:b2_refused:400:InvalidRequest|plain", "second");
    // A reason no row fails with any more (copied on a later delivery) is not reported.
    record("put:s3:b2_refused:403|plain", "gone");
    let mut stmt = db.prepare(export::REPORT_SAMPLES).unwrap();
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [(
            "check:s3:b2_refused:400:InvalidRequest|plain".to_string(),
            "first".to_string()
        )]
    );
    // A new run starts without them.
    for sql in export::RESET_LANES {
        db.execute(sql, []).unwrap();
    }
    let left: i64 = db
        .query_row("SELECT COUNT(*) FROM export_failure_samples", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(left, 0);

    // A report without samples reads as before, and writes none.
    let mut report = Report::default();
    let text = serde_json::to_string(&report).unwrap();
    assert!(!text.contains("failure_samples"));
    report
        .failure_samples
        .insert("k".into(), "B2 said <name> is bad".into());
    let back: Report = serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
    assert_eq!(back.failure_samples["k"], "B2 said <name> is bad");
}

#[test]
fn data_export_native_files_are_found_by_exact_name_and_checked_like_s3_objects() {
    use pigeon_ingest::audit::FailureCategory;
    use pigeon_ingest::export::native::{
        authorized_bucket_id, check_file, has_retention, listed_bucket_id, listed_file,
    };

    let auth = json!({"apiInfo": {"storageApi": {"allowed": {
        "buckets": [{"id": "bucket-id-1", "name": "example-export-bucket"}]}}}});
    assert_eq!(
        authorized_bucket_id(&auth, "example-export-bucket").as_deref(),
        Some("bucket-id-1")
    );
    assert_eq!(authorized_bucket_id(&auth, "example-backup-bucket"), None);
    let open = json!({"apiInfo": {"storageApi": {"allowed": {"buckets": null}}}});
    assert_eq!(authorized_bucket_id(&open, "example-export-bucket"), None);
    let listed = json!({"buckets": [{"bucketId": "bucket-id-2",
        "bucketName": "example-export-bucket"}]});
    assert_eq!(
        listed_bucket_id(&listed, "example-export-bucket").as_deref(),
        Some("bucket-id-2")
    );

    let now = 1_700_000_000_000u64;
    let file = json!({
        "fileName": "jpg/photo (1).jpg", "fileId": "f1", "action": "upload",
        "contentLength": 5, "fileInfo": {"sha256": SHA_A},
        "fileRetention": {"isClientAuthorizedToRead": true,
            "value": {"mode": "governance", "retainUntilTimestamp": now + 1}},
    });
    let list = json!({ "files": [file.clone()] });
    assert!(listed_file(&list, "jpg/photo (1).jpg").is_some());
    // The next name along is not this one.
    assert!(listed_file(&list, "jpg/photo (1).jp").is_none());
    let started = json!({"files": [{"fileName": "jpg/photo (1).jpg", "action": "start"}]});
    assert!(listed_file(&started, "jpg/photo (1).jpg").is_none());
    assert!(has_retention(&file));
    assert!(!has_retention(&json!({"fileName": "x"})));

    assert_eq!(check_file(&file, SHA_A, 5, now), Ok(()));
    assert_eq!(
        check_file(&file, SHA_B, 5, now),
        Err(FailureCategory::ExistingDiffers)
    );
    assert_eq!(
        check_file(&file, SHA_A, 6, now),
        Err(FailureCategory::ExistingDiffers)
    );
    assert_eq!(
        check_file(&file, SHA_A, 5, now + 1),
        Err(FailureCategory::NoRetention)
    );
    let mut hidden = file.clone();
    hidden["fileRetention"] = json!({"isClientAuthorizedToRead": false, "value": null});
    assert_eq!(
        check_file(&hidden, SHA_A, 5, now),
        Err(FailureCategory::NoRetention)
    );
}

#[test]
fn data_export_native_uploads_carry_the_s3_puts_type_name_and_checksum() {
    use pigeon_ingest::export::native::{start_large_body, upload_headers};

    let s3 = export::object_headers(
        "image/jpeg",
        "jpg/photo (1).jpg",
        SHA_A,
        Some("2025-03-14T10:00:00Z"),
    );
    let sha1 = "a9993e364706816aba3e25717850c26c9cd0d89d";
    let headers = upload_headers("jpg/photo (1).jpg", &s3, sha1);
    let get = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("X-Bz-File-Name"), Some("jpg/photo%20%281%29.jpg"));
    assert_eq!(get("Content-Type"), Some("image/jpeg"));
    assert_eq!(get("X-Bz-Content-Sha1"), Some(sha1));
    assert_eq!(get("X-Bz-Server-Side-Encryption"), Some("AES256"));
    assert_eq!(get("X-Bz-Info-sha256"), Some(SHA_A));
    assert_eq!(get("X-Bz-Info-modified"), Some("2025-03-14T10%3A00%3A00Z"));
    let disposition = get("X-Bz-Info-b2-content-disposition").unwrap();
    assert!(disposition.starts_with("attachment%3B%20filename%3D%22photo%20%281%29.jpg%22"));
    // No retention header: the bucket's default applies.
    assert!(
        !headers
            .iter()
            .any(|(n, _)| n.to_ascii_lowercase().contains("retention"))
    );
    let bare = export::object_headers("", "txt/a.txt", SHA_A, Some("not ascii \u{e9}"));
    let bare = upload_headers("txt/a.txt", &bare, sha1);
    assert!(!bare.iter().any(|(n, _)| n == "X-Bz-Info-modified"));
    assert!(bare.contains(&("Content-Type".into(), "application/octet-stream".into())));

    let body = start_large_body("bucket-id-1", "mov/clip (2).mov", &s3);
    assert_eq!(body["fileName"], "mov/clip (2).mov");
    assert_eq!(body["contentType"], "image/jpeg");
    assert_eq!(body["fileInfo"]["sha256"], SHA_A);
    assert_eq!(body["fileInfo"]["modified"], "2025-03-14T10:00:00Z");
    assert!(
        body["fileInfo"]["b2-content-disposition"]
            .as_str()
            .unwrap()
            .starts_with("attachment; filename=\"photo (1).jpg\"")
    );
    assert_eq!(body["serverSideEncryption"]["mode"], "SSE-B2");
}

#[test]
fn data_export_large_steps_from_older_messages_still_parse_and_go_native_from_part_one() {
    let old = json!({
        "sha256": SHA_A, "path": "mov/clip.mov", "r2_key": format!("blobs/sha256/{SHA_A}"),
        "size": export::PART_BYTES * 2 + 5, "content_type": "video/quicktime",
        "upload_id": "upload-1", "etags": ["0123456789abcdef0123456789abcdef"],
    });
    let mut large: Large = serde_json::from_value(old).unwrap();
    assert!(!large.native && large.file_id.is_none() && large.part_sha1s.is_empty());
    assert_eq!(
        large.next_range(),
        Some((export::PART_BYTES, export::PART_BYTES))
    );
    // An S3 copy's message carries none of the native fields.
    let text = serde_json::to_string(&large).unwrap();
    assert!(!text.contains("native") && !text.contains("file_id") && !text.contains("part_sha1s"));

    large.go_native();
    assert!(large.native && large.upload_id.is_none() && large.etags.is_empty());
    assert_eq!(large.next_range(), Some((0, export::PART_BYTES)));
    large.file_id = Some("file-1".into());
    large.part_sha1s = vec!["a".repeat(40), "b".repeat(40)];
    assert_eq!(large.next_range(), Some((export::PART_BYTES * 2, 5)));
    let step = export::Step::Large(Box::new(large));
    let text = serde_json::to_string(&step).unwrap();
    assert_eq!(serde_json::from_str::<export::Step>(&text).unwrap(), step);
}

/// A run keeps the lane count it was made with, whatever a later Worker's: its pages read
/// `RUN_LANES`. Lanes whose steps were lost (dead-lettered) stall the run; their cursors read
/// as open, and resuming each where it stands copies every row once and claims the index once.
#[test]
fn data_export_lanes_keep_their_run_count_and_resume_where_they_stand() {
    use std::collections::BTreeMap;
    assert_eq!(export::run_lanes(16), 16);
    assert_eq!(export::run_lanes(0), export::COPY_LANES);
    assert_eq!(export::run_lanes(-1), export::COPY_LANES);

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(export::SCHEMA).unwrap();
    db.execute_batch(export::LANES_SCHEMA).unwrap();
    db.execute_batch(export::SAMPLES_SCHEMA).unwrap();
    for seq in 1..=3_000_i64 {
        db.execute(
            "INSERT INTO export_objects (sha256, seq, path, path_key, folder, r2_key, size, \
             content_type, origin, renamed, ext_added, state) \
             VALUES (?1, ?2, ?3, ?3, 'pdf', 'k', 10, 'application/pdf', 'file', 0, 0, 'named')",
            rusqlite::params![format!("{seq:064}"), seq, format!("pdf/{seq}.pdf")],
        )
        .unwrap();
    }
    // A run made with 16 lanes, by an earlier Worker.
    for lane in 0..16_u32 {
        db.query_row(export::FAN_OUT_LANE, rusqlite::params![lane, 0], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    }
    let counted: i64 = db.query_row(export::RUN_LANES, [], |r| r.get(0)).unwrap();
    let lanes = export::run_lanes(counted);
    assert_eq!(lanes, 16, "the run's count, not this Worker's");
    let open = |db: &rusqlite::Connection| -> Vec<(u32, i64)> {
        db.prepare(export::OPEN_LANES)
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(open(&db).len(), 16);

    // Every lane runs; lanes 0, 3 and 12 lose their step after a few pages.
    let lost = [0_u32, 3, 12];
    let mut copies: BTreeMap<i64, u32> = BTreeMap::new();
    let cursors: Vec<(u32, i64, u32)> = (0..16).map(|l| (l, 0, 0)).collect();
    let mut claims = 0;
    let run = |db: &rusqlite::Connection,
               cursors: Vec<(u32, i64, u32)>,
               copies: &mut BTreeMap<i64, u32>,
               claims: &mut usize,
               lose: bool| {
        let mut cursors = cursors;
        let mut rounds = 0;
        while !cursors.is_empty() {
            rounds += 1;
            assert!(rounds < 1_000, "the lanes never finish");
            let mut next = Vec::new();
            for (lane, after, pages) in cursors {
                if lose && lost.contains(&lane) && pages == 2 {
                    continue; // its step went to the dead-letter queue
                }
                match deliver_in(db, lanes, lane, after, copies) {
                    Delivered::Next(last) => next.push((lane, last, pages + 1)),
                    Delivered::Finished { claimed } => *claims += usize::from(claimed),
                    Delivered::Dropped => panic!("a lane's own message was dropped"),
                }
            }
            cursors = next;
        }
    };
    run(&db, cursors, &mut copies, &mut claims, true);
    assert_eq!(claims, 0, "a run with lost lanes never claims its index");
    let stuck = open(&db);
    assert_eq!(stuck.iter().map(|(l, _)| *l).collect::<Vec<_>>(), lost);
    assert!(stuck.iter().all(|(_, after)| *after > 0));

    // Resuming queues each open lane where it stands.
    let steps = export::resume_steps(&stuck);
    let resumed: Vec<(u32, i64, u32)> = steps
        .iter()
        .map(|s| match s {
            export::Step::Copy {
                after_seq,
                page: 0,
                lane: Some(lane),
            } => (*lane, *after_seq, 0),
            other => panic!("not a lane's page: {other:?}"),
        })
        .collect();
    assert_eq!(
        resumed.iter().map(|(l, a, _)| (*l, *a)).collect::<Vec<_>>(),
        stuck
    );
    run(&db, resumed, &mut copies, &mut claims, false);
    assert_eq!(claims, 1);
    assert!(open(&db).is_empty());
    assert_eq!(
        copies.keys().copied().collect::<Vec<_>>(),
        (1..=3_000).collect::<Vec<_>>()
    );
    assert!(copies.values().all(|n| *n == 1), "{copies:?}");
}

#[test]
fn data_export_mail_index_pages_walk_the_key_and_never_sort_every_item() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for m in pigeon_ingest::datastore::MIGRATIONS {
        db.execute_batch(m.sql).unwrap();
    }
    let plan: Vec<String> = db
        .prepare(&format!("EXPLAIN QUERY PLAN {}", export::SELECT_MAIL_ROWS))
        .unwrap()
        .query_map(rusqlite::params!["", 2000], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        plan.iter()
            .all(|step| !step.contains("TEMP B-TREE") && !step.contains("items_parent")),
        "{plan:?}"
    );
    let insert = "INSERT INTO items (item_id, sha256, size, media_type, kind, parent_id, first_seen, \
status, version) VALUES (?1, ?1, 1, ?2, 'file', ?3, '2026-01-01', 'ok', 1)";
    for n in 0..30 {
        let id = format!("i{n:03}");
        let (media, parent) = match n % 3 {
            0 => ("message/rfc822", None),
            1 => ("message/rfc822", Some("i000")),
            _ => ("image/jpeg", None),
        };
        db.execute(insert, rusqlite::params![id, media, parent])
            .unwrap();
    }
    let page = |after: &str| -> Vec<String> {
        db.prepare(export::SELECT_MAIL_ROWS)
            .unwrap()
            .query_map(rusqlite::params![after, 4], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(page(""), ["i000", "i003", "i006", "i009"]);
    assert_eq!(page("i009"), ["i012", "i015", "i018", "i021"]);
    assert_eq!(page("i027"), Vec::<String>::new());
}

#[test]
fn data_export_retry_copies_only_what_a_finished_run_left_and_names_nothing() {
    const NOW: u64 = 1_796_083_200_000;
    let run_record = record(Some(export_value("run", 1)));
    let dry = record(Some(export_value("dry_run", 0)));
    let generation = data_store::export_binding(&run_record).unwrap().generation;
    let started = Run {
        generation: generation.clone(),
        mode: "run".into(),
        started_ms: NOW - 3_600_000,
    };
    let at = |phase: &str| Progress {
        generation: generation.clone(),
        phase: phase.into(),
        pages: 0,
        updated_ms: NOW,
    };
    // Only a finished run, of this generation, retries.
    assert_eq!(
        data_export::retry_refusal(&run_record, Some(&started), Some(&at("finished"))),
        None
    );
    for phase in ["naming", "copying", "indexing", "retrying"] {
        assert!(
            data_export::retry_refusal(&run_record, Some(&started), Some(&at(phase))).is_some(),
            "{phase}"
        );
    }
    assert!(data_export::retry_refusal(&run_record, None, Some(&at("finished"))).is_some());
    assert!(data_export::retry_refusal(&run_record, Some(&started), None).is_some());
    assert!(data_export::retry_refusal(&record(None), Some(&started), None).is_some());
    let dry_generation = data_store::export_binding(&dry).unwrap().generation;
    let dry_run = Run {
        generation: dry_generation.clone(),
        mode: "dry_run".into(),
        ..started.clone()
    };
    let dry_done = Progress {
        generation: dry_generation,
        ..at("finished")
    };
    assert!(
        data_export::retry_refusal(&dry, Some(&dry_run), Some(&dry_done)).is_some(),
        "a dry run copies nothing"
    );
    // Mail still coming in: refused.
    let mut mailing = run_record.clone();
    mailing.capabilities.insert(
        data_store::MAIL_IMPORT.into(),
        mailing.capabilities["data"].clone(),
    );
    assert!(
        data_export::retry_refusal(&mailing, Some(&started), Some(&at("finished")))
            .unwrap()
            .contains("mail")
    );
    // More stored blobs than the run named (mail rows aside): refused.
    let mut named = Report::default();
    for (origin, n) in [("file", 5_u64), ("member", 2), ("unpacked", 1), ("mail", 4)] {
        named.by_origin.insert(
            origin.into(),
            Tally {
                objects: n,
                bytes: 0,
            },
        );
    }
    assert_eq!(export::named_blobs(&named), 8);
    assert_eq!(data_export::unnamed_refusal(8, &named), None);
    assert_eq!(data_export::unnamed_refusal(7, &named), None);
    assert!(
        data_export::unnamed_refusal(11, &named)
            .unwrap()
            .contains("round + 1")
    );

    // Its message: a retry page from the start, under both generations.
    let value =
        serde_json::to_value(data_export::retry_message("backup-gen", &generation)).unwrap();
    assert_eq!(value["generation"], "backup-gen");
    assert_eq!(value["export"], generation.as_str());
    assert_eq!(
        value["step"],
        json!({"step": "retry", "after_seq": 0, "page": 0})
    );
    let back: Message = serde_json::from_value(value).unwrap();
    assert_eq!(back.generation(), "backup-gen");

    // While it runs, the status says so over the last report.
    let report = Report {
        schema_version: 1,
        generation: generation.clone(),
        mode: "run".into(),
        ..Report::default()
    };
    let answer = data_export::status_answer(
        &run_record,
        Some(&started),
        Some(&at("retrying")),
        Some(&report),
    );
    let notes = answer["notes"].to_string();
    assert!(notes.contains("Retrying"), "{notes}");
    assert!(!notes.contains("failed or are missing"), "{notes}");

    // In the store: every migration, a finished run's rows and lanes.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for m in pigeon_ingest::datastore::MIGRATIONS {
        db.execute_batch(m.sql).unwrap();
    }
    let states = [
        "copied", "failed", "copied", "named", "missing", "queued", "skipped",
    ];
    for seq in 1..=700_i64 {
        let sha = format!("{seq:064}");
        let state = states[(seq as usize) % states.len()];
        db.execute(
            "INSERT INTO export_objects (sha256, seq, path, path_key, folder, r2_key, size, \
             content_type, origin, renamed, ext_added, state) \
             VALUES (?1, ?2, ?3, ?3, 'pdf', 'k', 10, 'application/pdf', 'file', 0, 0, ?4)",
            rusqlite::params![sha, seq, format!("pdf/{seq}.pdf"), state],
        )
        .unwrap();
        db.execute(
            "INSERT INTO index_blobs (sha256, blake3, size, mime, kind, r2_key, first_run, \
             first_seen_ms) VALUES (?1, ?1, 10, 'application/pdf', 'file', 'k', 'r', ?2)",
            rusqlite::params![sha, seq],
        )
        .unwrap();
    }
    for lane in 0..8_u32 {
        db.query_row(export::FAN_OUT_LANE, rusqlite::params![lane, 700], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
        db.execute(export::FINISH_LANE, rusqlite::params![lane, 700])
            .unwrap();
    }
    db.query_row(export::CLAIM_INDEX, [], |r| r.get::<_, i64>(0))
        .unwrap();
    db.execute(export::RECORD_SAMPLE, rusqlite::params!["r", "d"])
        .unwrap();

    // The count a retry compares with the report.
    let blobs: i64 = db.query_row(export::COUNT_BLOBS, [], |r| r.get(0)).unwrap();
    assert_eq!(blobs, 700);

    // The start: only the retry's lane open, samples gone, queued counted as still to copy.
    for sql in export::RETRY_START {
        db.execute_batch(sql).unwrap();
    }
    let open: Vec<(i64, i64)> = db
        .prepare(export::OPEN_LANES)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(open, [(i64::from(export::RETRY_LANE), 0)]);
    let counted: i64 = db.query_row(export::RUN_LANES, [], |r| r.get(0)).unwrap();
    assert_eq!(counted, 1);
    let samples: i64 = db
        .query_row("SELECT COUNT(*) FROM export_failure_samples", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(samples, 0);

    // The pages read through the state index and walk only the rows still to copy.
    let plan: Vec<String> = db
        .prepare(&format!("EXPLAIN QUERY PLAN {}", export::SELECT_RETRY))
        .unwrap()
        .query_map(rusqlite::params![0, 48], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        plan.iter().any(|s| s.contains("export_objects_state")),
        "{plan:?}"
    );
    let mut seen = Vec::new();
    let mut after = 0_i64;
    loop {
        let page: Vec<(i64, String)> = db
            .prepare(export::SELECT_RETRY)
            .unwrap()
            .query_map(rusqlite::params![after, export::COPY_PAGE], |r| {
                Ok((r.get(0)?, r.get(7)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let Some(last) = page.last() else {
            db.execute(
                export::FINISH_LANE,
                rusqlite::params![export::RETRY_LANE, after],
            )
            .unwrap();
            break;
        };
        let last = last.0;
        assert!(page.iter().all(|(_, s)| export::copy_wanted(s)), "{page:?}");
        seen.extend(page.iter().map(|(seq, _)| *seq));
        let moved: Vec<i64> = db
            .prepare(export::ADVANCE_LANE)
            .unwrap()
            .query_map(rusqlite::params![export::RETRY_LANE, after, last], |r| {
                r.get(0)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(moved.len(), 1);
        after = last;
    }
    let wanted: Vec<i64> = (1..=700_i64)
        .filter(|seq| {
            matches!(
                states[(*seq as usize) % states.len()],
                "failed" | "named" | "missing" | "queued"
            )
        })
        .collect();
    assert_eq!(seen, wanted);
    // Its lane done, the index is claimed once.
    let claimed: Vec<i64> = db
        .prepare(export::CLAIM_INDEX)
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(claimed, [-1]);
}

#[test]
fn data_export_stalled_retries_and_index_waits_resume_and_large_copies_wait_out_b2() {
    const NOW: u64 = 1_796_083_200_000;
    const HOUR: u64 = 3_600_000;
    let run_record = record(Some(export_value("run", 1)));
    let generation = data_store::export_binding(&run_record).unwrap().generation;
    let started = Run {
        generation: generation.clone(),
        mode: "run".into(),
        started_ms: NOW - 9 * HOUR,
    };
    let at = |phase: &str, updated_ms: u64| Progress {
        generation: generation.clone(),
        phase: phase.into(),
        pages: 2,
        updated_ms,
    };
    // A retry and an index wait stall like a copy; naming, indexing and a finish never do.
    for phase in export::RESUMABLE {
        assert!(
            data_export::stalled(Some(&at(phase, NOW - 3 * HOUR)), NOW),
            "{phase}"
        );
        assert!(
            !data_export::stalled(Some(&at(phase, NOW - HOUR)), NOW),
            "{phase}"
        );
        assert_eq!(
            data_export::resume_refusal(
                &run_record,
                Some(&started),
                Some(&at(phase, NOW - 3 * HOUR)),
                NOW
            ),
            None,
            "{phase}"
        );
    }
    for phase in ["naming", "indexing", "finished"] {
        assert!(
            !data_export::stalled(Some(&at(phase, NOW - 9 * HOUR)), NOW),
            "{phase}"
        );
        assert!(
            data_export::resume_refusal(
                &run_record,
                Some(&started),
                Some(&at(phase, NOW - 9 * HOUR)),
                NOW
            )
            .is_some()
        );
    }

    // What each picks up: a retry its lane, or (done) the index; a wait the index.
    let step = |m: &Message| serde_json::to_value(m).unwrap()["step"].clone();
    let retry = data_export::resume_messages("g", &generation, "retrying", &[(0, 4_021)]);
    assert_eq!(
        retry.iter().map(step).collect::<Vec<_>>(),
        [json!({"step": "retry", "after_seq": 4_021, "page": 0})]
    );
    for (phase, open) in [
        ("retrying", &[][..]),
        ("waiting", &[][..]),
        ("waiting", &[(0, 9)][..]),
    ] {
        let index = data_export::resume_messages("g", &generation, phase, open);
        assert_eq!(index.len(), 1, "{phase}");
        assert_eq!(step(&index[0])["step"], "index", "{phase}");
        assert_eq!(step(&index[0])["file"], "csv", "{phase}");
    }
    assert!(export::resume_plan("copying", &[]).is_empty());
    assert!(export::resume_plan("naming", &[(0, 1)]).is_empty());

    // A wait says how many large uploads it waits on.
    let answer =
        data_export::status_answer(&run_record, Some(&started), Some(&at("waiting", NOW)), None);
    let notes = answer["notes"].to_string();
    assert!(notes.contains("Waiting for 2 large upload(s)"), "{notes}");

    // A large copy carries how often it waited out B2; older messages have none.
    let older = json!({"step": "large", "sha256": "ab", "path": "mov/a.mov", "r2_key": "k",
        "size": 1, "content_type": "video/quicktime", "from_backup": false, "etags": [],
        "digest": {"state": [1779033703, 3144134277u32, 1013904242, 2773480762u32, 1359893119,
            2600822924u32, 528734635, 1541459225], "bytes": 0}});
    let export::Step::Large(mut large) = serde_json::from_value::<export::Step>(older).unwrap()
    else {
        panic!("not a large step");
    };
    assert_eq!(large.deferrals, 0);
    assert!(
        serde_json::to_value(&*large)
            .unwrap()
            .get("deferrals")
            .is_none()
    );
    large.deferrals = 3;
    assert_eq!(serde_json::to_value(&*large).unwrap()["deferrals"], 3);
    assert_eq!(export::DEFER_SECONDS * export::LARGE_DEFERRALS, 2 * 3_600);
}

#[test]
fn data_export_quiet_large_uploads_are_listed_requeued_on_a_new_chain_or_lost() {
    const NOW: i64 = 1_796_083_200_000;
    const MIN: i64 = 60_000;
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(export::SCHEMA).unwrap();
    db.execute_batch(export::LARGE_SCHEMA).unwrap();
    let ids: Vec<&str> = pigeon_ingest::datastore::MIGRATIONS
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids.last(), Some(&export::LARGE_MIGRATION));
    for (seq, sha, state) in [
        (1, SHA_A, "queued"),
        (2, SHA_B, "queued"),
        (3, SHA_C, "copied"),
    ] {
        db.execute(
            "INSERT INTO export_objects (sha256, seq, path, path_key, folder, r2_key, size, \
             content_type, origin, renamed, ext_added, state) VALUES (?1, ?2, ?3, ?3, 'mov', \
             ?4, 796081404, 'video/quicktime', 'file', 0, 0, ?5)",
            rusqlite::params![
                sha,
                seq,
                format!("mov/clip-{seq}.mov"),
                format!("k{seq}"),
                state
            ],
        )
        .unwrap();
    }
    let returning = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<(i64, Option<i64>)> {
        let mut st = db.prepare(sql).unwrap();
        let names: Vec<String> = st.column_names().iter().map(|c| c.to_string()).collect();
        st.query_map(params, |r| {
            Ok((
                r.get::<_, i64>(0)?,
                if names.len() > 1 { r.get(1)? } else { None },
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };

    // The copy pass starts a chain; its deliveries move it.
    assert_eq!(returning(export::START_LARGE, &[&SHA_A, &NOW]), [(1, None)]);
    let touch = |chain: i64, at: i64| {
        returning(export::TOUCH_LARGE, &[&SHA_A, &chain, &at, &2_i64, &5_i64]).len()
    };
    assert_eq!(touch(1, NOW + MIN), 1);
    // Queued again: a new chain, so the older one's next delivery finds no row and stops.
    assert_eq!(
        returning(export::REQUEUE_LARGE, &[&SHA_A, &(NOW + 2 * MIN)]),
        [(2, Some(1))]
    );
    assert_eq!(touch(1, NOW + 3 * MIN), 0);
    assert_eq!(touch(2, NOW + 3 * MIN), 1);
    let (touched, parts, deferrals): (i64, i64, i64) = db
        .query_row(
            "SELECT touched_ms, parts, deferrals FROM export_large WHERE sha256 = ?1",
            [SHA_A],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((touched, parts, deferrals), (NOW + 3 * MIN, 5, 2));
    // A new copy pass (a retry) starts its own chain, its requeues back to none.
    assert_eq!(returning(export::START_LARGE, &[&SHA_A, &NOW]), [(3, None)]);
    // A copy queued before chains (chain 0, no row) is its own.
    assert_eq!(
        returning(export::TOUCH_LARGE, &[&SHA_C, &0_i64, &NOW, &0_i64, &0_i64]).len(),
        1
    );

    // The queued ones, each with how it last moved (none for one queued before chains),
    // found through the state index.
    let plan: String = db
        .prepare(&format!("EXPLAIN QUERY PLAN {}", export::SELECT_QUEUED))
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("; ");
    assert!(plan.contains("export_objects_state"), "{plan}");
    let mut st = db.prepare(export::SELECT_QUEUED).unwrap();
    let names: Vec<String> = st.column_names().iter().map(|c| c.to_string()).collect();
    let rows: Vec<Value> = st
        .query_map([], |r| {
            let mut row = serde_json::Map::new();
            for (i, name) in names.iter().enumerate() {
                let v: rusqlite::types::Value = r.get(i)?;
                row.insert(
                    name.clone(),
                    match v {
                        rusqlite::types::Value::Integer(n) => json!(n),
                        rusqlite::types::Value::Text(t) => json!(t),
                        _ => Value::Null,
                    },
                );
            }
            Ok(Value::Object(row))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["chain"], 3);
    assert_eq!(rows[1]["touched_ms"], Value::Null);

    // The index wait: moving, quiet (queued again), quiet too often (lost).
    use export::Verdict;
    assert_eq!(
        export::large_verdict(Some(NOW - 44 * MIN), 0, NOW),
        Verdict::Moving
    );
    assert_eq!(
        export::large_verdict(Some(NOW - 46 * MIN), 0, NOW),
        Verdict::Requeue
    );
    assert_eq!(export::large_verdict(None, 1, NOW), Verdict::Requeue);
    assert_eq!(
        export::large_verdict(None, export::LARGE_REQUEUES, NOW),
        Verdict::Lose
    );
    assert_eq!(
        export::large_verdict(Some(NOW - MIN), export::LARGE_REQUEUES, NOW),
        Verdict::Moving
    );
    // Quiet means longer than a live upload ever rests between deliveries.
    const { assert!(export::REQUEUE_IDLE_MS > export::DEFER_SECONDS as i64 * 1_000) };
    const { assert!(export::LARGE_IDLE_MS > export::REQUEUE_IDLE_MS) };
    assert!(export::requeue_wanted(None, NOW));
    assert!(export::requeue_wanted(Some(NOW - 21 * MIN), NOW));
    assert!(!export::requeue_wanted(Some(NOW - 19 * MIN), NOW));

    // Status lists them by sequence number and type folder, never by path.
    let uploads = data_export::large_uploads(&rows, NOW + 30 * MIN);
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0]["seq"], 1);
    assert_eq!(uploads[0]["folder"], "mov");
    assert_eq!(
        uploads[0]["parts"],
        796_081_404_u64.div_ceil(export::PART_BYTES)
    );
    assert_eq!(uploads[0]["quiet_minutes"], 30);
    assert_eq!(uploads[0]["quiet"], true);
    assert_eq!(uploads[1]["quiet_minutes"], Value::Null);
    let listed = serde_json::to_string(&uploads).unwrap();
    assert!(!listed.contains("clip"), "{listed}");
    assert!(!listed.contains(SHA_A), "{listed}");
    let note = data_export::quiet_note(&uploads).unwrap();
    assert!(note.contains("2 of the large uploads"), "{note}");
    assert!(data_export::quiet_note(&data_export::large_uploads(&rows[..1], NOW)).is_none());

    // Requeue runs while large uploads can: copying, retrying or waiting, of a started run.
    let run_record = record(Some(export_value("run", 1)));
    let generation = data_store::export_binding(&run_record).unwrap().generation;
    let started = Run {
        generation: generation.clone(),
        mode: "run".into(),
        started_ms: NOW as u64,
    };
    let at = |phase: &str| Progress {
        generation: generation.clone(),
        phase: phase.into(),
        pages: 3,
        updated_ms: NOW as u64,
    };
    for phase in export::RESUMABLE {
        assert_eq!(
            data_export::requeue_refusal(&run_record, Some(&started), Some(&at(phase))),
            None,
            "{phase}"
        );
    }
    for phase in ["naming", "indexing", "finished"] {
        assert!(
            data_export::requeue_refusal(&run_record, Some(&started), Some(&at(phase))).is_some(),
            "{phase}"
        );
    }
    assert!(data_export::requeue_refusal(&run_record, None, Some(&at("waiting"))).is_some());

    // A requeued copy carries its chain; one queued before chains has none.
    let large = Large::fresh(SHA_A, "mov/a.mov", "k", 9, "video/quicktime", None, 4);
    let v = serde_json::to_value(&large).unwrap();
    assert_eq!(v["chain"], 4);
    assert_eq!(v["upload_id"], Value::Null);
    let older = Large::fresh(SHA_A, "mov/a.mov", "k", 9, "video/quicktime", None, 0);
    let v = serde_json::to_value(&older).unwrap();
    assert!(v.get("chain").is_none());
    assert_eq!(serde_json::from_value::<Large>(v).unwrap().chain, 0);
}

#[test]
fn data_export_pages_start_at_most_four_large_copies_and_cut_the_same_when_delivered_again() {
    const BIG: u64 = export::SINGLE_MAX + 1;
    const SMALL: u64 = 1_024;
    // small, large, small, large, large, small, large
    let page = [
        (SMALL, true),
        (BIG, true),
        (SMALL, true),
        (BIG, true),
        (BIG, true),
        (SMALL, true),
        (BIG, true),
    ];
    assert_eq!(
        export::large_cap(&page, export::LARGE_CONCURRENCY),
        page.len()
    );
    assert_eq!(export::large_cap(&page, 2), 4);
    assert_eq!(export::large_cap(&page, 1), 3);
    // No slot: the rows before the first large copy, or none when it leads.
    assert_eq!(export::large_cap(&page, 0), 1);
    assert_eq!(export::large_cap(&page[1..], 0), 0);
    // Every slot taken by others counts below zero the same.
    assert_eq!(export::large_cap(&page, -3), 1);
    // Delivered again after its first two large copies were queued (no longer wanted, and now
    // filling two of the slots): the page cuts at the same row.
    let again = [
        (SMALL, false),
        (BIG, false),
        (SMALL, false),
        (BIG, false),
        (BIG, true),
        (SMALL, true),
        (BIG, true),
    ];
    assert_eq!(export::large_cap(&again, 0), export::large_cap(&page, 2));
    // A page of small copies, or of large ones copied already, never waits on the cap.
    assert_eq!(export::large_cap(&[(SMALL, true); 5], 0), 5);
    assert_eq!(export::large_cap(&[(BIG, false); 3], 0), 3);
    const { assert!(export::LARGE_CAP_WAIT_SECONDS < export::DEFER_SECONDS) };
}
