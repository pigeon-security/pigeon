//! Dehydrating a Data store (docs/plans/data-dehydrate.md): the freeze, the verify job's pure
//! parts (outcomes, bucket checks, manifest, report, resumption) and `data_dehydrate_status`.
//! Both a dedicated linked account and a shared account tenant. Placeholders only.

use std::collections::BTreeMap;

use pigeon_capabilities::data_dehydrate::{self, Run};
use pigeon_capabilities::data_store::{self, Dehydrate, DehydrateReport};
use pigeon_capabilities::instances::{
    data_plan::{self, QueueConsumer, SeenData},
    plan::{self, Ledger, Step},
    record::Instance,
};
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::dehydrate::{
    self, B2Head, Binding, BucketChecks, Counts, Index, MailAnswer, ManifestLine, ManifestRef,
    Outcome, PageResults, Progress, Report, State, Totals,
};
use pigeon_ingest::dehydrate::{
    Candidate, LargeHashing, PageStep, ShaSource, UnreadableByReason, UnreadableReason,
};
use serde_json::{Value, json};

const DAY: u64 = 86_400_000;
/// A fixed "now": 2026-12-01T00:00:00Z.
const NOW: u64 = 1_796_083_200_000;

/// A Data store with a B2 backup and its Jobs audit bucket, in a dedicated linked account or,
/// `shared`, as a shared account tenant; `dehydrate` its `data.dehydrate`, if any.
fn record(shared: bool, dehydrate: Option<Value>) -> Instance {
    let mut data = json!({
        "placement": "own_worker",
        "backup": {"bucket": "example-backup-bucket",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006"},
    });
    if let Some(d) = dehydrate {
        data["dehydrate"] = d;
    }
    serde_json::from_value(json!({
        "id": "tenant-a",
        "title": "tenant-a",
        "account": {"kind": "linked", "account_id": "00000000000000000000000000000001"},
        "shared_sites": shared,
        "data": data,
        "jobs": {"audit_bucket": "tenant-a-jobs-audit"},
        "version": 7
    }))
    .unwrap()
}

fn frozen() -> Value {
    json!({"state": "frozen", "since_ms": NOW - DAY})
}

/// What the account has once the backup was planned and applied.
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

/// The ledger of a store planned and applied once, not being dehydrated.
fn deployed(seen: &SeenData) -> Ledger {
    let base = Ledger {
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
    let mut ledger = base.clone();
    for step in data_plan::data_steps(&record(false, None), &first, &base, None)
        .iter()
        .filter(|s| s.changes())
    {
        plan::record(&mut ledger, step);
    }
    ledger
}

const PRIVATE_ACL: &str = "<AccessControlPolicy><Owner><ID>account</ID></Owner><AccessControlList><Grant><Grantee><ID>account</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>";
const GOVERNANCE: &str = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention><Mode>GOVERNANCE</Mode><Days>30</Days></DefaultRetention></Rule></ObjectLockConfiguration>";

/// The backup key's `allowed`, exactly the backup's rights, plus `extra`.
fn allowed(extra: &[&str]) -> Value {
    let mut caps = vec![
        "listBuckets",
        "listFiles",
        "readBuckets",
        "readFiles",
        "writeFiles",
        "readBucketRetentions",
        "readFileRetentions",
    ];
    caps.extend(extra);
    json!({"buckets": [{"id": "b", "name": "example-backup-bucket"}], "capabilities": caps,
           "namePrefix": null})
}

/// B2's HEAD of a good copy of `key` with bytes `sha` and `size`, locked `days` from NOW.
fn head(key: &str, size: u64, sha: &str, days: u64) -> B2Head {
    B2Head {
        length: Some(size),
        sha256: Some(sha.into()),
        r2_key: Some(dehydrate::encoded_key(key)),
        lock_mode: Some("GOVERNANCE".into()),
        retain_until: Some(iso(NOW + days * DAY)),
    }
}

/// `ms` as `YYYY-MM-DDTHH:MM:SS.mmmZ`, for B2's retain-until header.
fn iso(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

fn sha(text: &str) -> String {
    pigeon_ingest::datastore::sha256_hex(text.as_bytes())
}

/// Freezing is refused while work is unfinished, naming each piece; a person freezes and
/// unfreezes, but only a verify run sets `verified` and only the deletion `dehydrated`, which
/// then stays. The record checks what `data.dehydrate` needs, on both account kinds.
#[test]
fn data_dehydrate_freeze_is_refused_while_work_is_unfinished() {
    let why = data_store::dehydrate_freeze_refusal(&[
        "ingest run run-0001 is not finished".into(),
        "a publishing job is not finished".into(),
    ])
    .unwrap();
    println!("freeze refused: {why}");
    assert!(why.contains("ingest run run-0001 is not finished"), "{why}");
    assert!(why.contains("a publishing job is not finished"), "{why}");
    assert_eq!(data_store::dehydrate_freeze_refusal(&[]), None);

    for shared in [false, true] {
        let none = record(shared, None);
        let frozen_rec = record(shared, Some(frozen()));
        let report = json!({"generation": "1796000000000", "digest": "d".repeat(64)});
        let verified = record(
            shared,
            Some(json!({"state": "verified", "since_ms": NOW - DAY, "report": report})),
        );
        let mut manifest = report.clone();
        manifest["manifest"] = json!({"bucket": "example-backup-bucket",
            "index": "backup/v1/manifests/1796000000000/index.json", "parts": 1,
            "digest": "e".repeat(64)});
        let dehydrated = record(
            shared,
            Some(json!({"state": "dehydrated", "since_ms": NOW - DAY, "report": manifest})),
        );

        // The record's own checks: none for these, on either account kind.
        for r in [&frozen_rec, &verified, &dehydrated] {
            let problems = data_store::own_field_problems(r);
            assert!(
                !problems.iter().any(|(_, m)| m.contains("ehydrat")),
                "{problems:?}"
            );
        }
        // A dehydrate with no backup, or a verified one with no report, is refused.
        let mut bare = serde_json::to_value(&frozen_rec).unwrap();
        bare["data"].as_object_mut().unwrap().remove("backup");
        let bare: Instance = serde_json::from_value(bare).unwrap();
        assert!(
            data_store::own_field_problems(&bare)
                .iter()
                .any(|(p, m)| *p == "dehydrate" && m.contains("B2 backup"))
        );
        let reportless = record(shared, Some(json!({"state": "verified", "since_ms": 1})));
        assert!(
            data_store::own_field_problems(&reportless)
                .iter()
                .any(|(p, _)| *p == "dehydrate")
        );

        // A person freezes, and unfreezes from frozen or verified.
        assert!(data_store::freezes(Some(&none), &frozen_rec));
        assert!(!data_store::freezes(Some(&frozen_rec), &frozen_rec));
        assert_eq!(
            data_store::dehydrate_edit_problem(Some(&none), &frozen_rec),
            None
        );
        assert_eq!(
            data_store::dehydrate_edit_problem(Some(&frozen_rec), &none),
            None
        );
        assert_eq!(
            data_store::dehydrate_edit_problem(Some(&verified), &none),
            None
        );
        assert_eq!(
            data_store::dehydrate_edit_problem(Some(&verified), &frozen_rec),
            None
        );
        // Never verified or dehydrated by hand; never unfrozen once dehydrated.
        assert!(data_store::dehydrate_edit_problem(Some(&frozen_rec), &verified).is_some());
        assert!(data_store::dehydrate_edit_problem(Some(&verified), &dehydrated).is_some());
        let stays = data_store::dehydrate_edit_problem(Some(&dehydrated), &none).unwrap();
        assert!(stays.contains("R2 bucket is deleted"), "{stays}");

        // The platform's own writes: frozen to verified, verified to dehydrated, verified back
        // to frozen; nothing else, and nothing else of the record.
        assert_eq!(
            data_store::dehydrate_system_problem(&frozen_rec, &verified),
            None
        );
        assert_eq!(
            data_store::dehydrate_system_problem(&verified, &dehydrated),
            None
        );
        assert_eq!(
            data_store::dehydrate_system_problem(&verified, &frozen_rec),
            None
        );
        assert!(data_store::dehydrate_system_problem(&frozen_rec, &dehydrated).is_some());
        assert!(data_store::dehydrate_system_problem(&dehydrated, &frozen_rec).is_some());
        let mut retitled = verified.clone();
        retitled.title = "another".into();
        assert!(data_store::dehydrate_system_problem(&frozen_rec, &retitled).is_some());
    }
}

/// A frozen store's Worker refuses every write route and keeps its reads; mail gets a
/// temporary failure (4xx), never a bounce. The plan re-uploads the Worker frozen, then with
/// no bucket once dehydrated, on both account kinds; a store not being dehydrated is as before.
#[test]
fn data_dehydrate_frozen_worker_refuses_writes_and_answers_mail_4xx() {
    use pigeon_ingest::{
        archive_delete, browse_call, datastore, mail_backfill, managed_destination, protocol,
    };
    for write in [
        protocol::START_PATH,
        managed_destination::PATH,
        archive_delete::PATH,
        mail_backfill::PATH,
        "/data/mail-import",
        "/data/mail-import/staged",
    ] {
        assert!(dehydrate::refuses_while_frozen(write), "{write}");
    }
    for read in [
        datastore::CALL_PATH,
        browse_call::PATH,
        protocol::STOP_PATH,
        "/ingest/health",
    ] {
        assert!(!dehydrate::refuses_while_frozen(read), "{read}");
    }
    let mail = dehydrate::mail_answer(Some(Binding::Frozen));
    assert_eq!(mail.smtp_class(), 4);
    let MailAnswer::TemporaryFailure(reply) = mail else {
        panic!("{mail:?}")
    };
    assert!(reply.starts_with("451 4."), "{reply}");
    println!("frozen mail answer: {reply}");
    assert_eq!(dehydrate::mail_answer(None), MailAnswer::Accept);
    assert_eq!(dehydrate::mail_answer(None).smtp_class(), 2);

    for shared in [false, true] {
        let seen = ready();
        let ledger = deployed(&seen);
        // Not being dehydrated: the Worker is at rest and its step binds nothing new.
        let rest = data_plan::data_steps(&record(shared, None), &seen, &ledger, None);
        assert!(
            !rest
                .iter()
                .any(|s| matches!(s, Step::UploadDataWorker { .. }))
        );
        assert!(!serde_json::to_string(&rest).unwrap().contains("dehydrate"));

        let frozen_rec = record(shared, Some(frozen()));
        assert_eq!(
            data_store::dehydrate_binding(&frozen_rec),
            Some(Binding::Frozen)
        );
        let steps = data_plan::data_steps(&frozen_rec, &seen, &ledger, None);
        let upload = steps
            .iter()
            .find(|s| matches!(s, Step::UploadDataWorker { .. }))
            .unwrap_or_else(|| panic!("{steps:?}"));
        let Step::UploadDataWorker {
            dehydrate,
            replaces,
            ..
        } = upload
        else {
            unreachable!()
        };
        assert_eq!(*dehydrate, Some(Binding::Frozen));
        assert!(*replaces);
        let line = plan::describe(std::slice::from_ref(upload))[0]
            .as_str()
            .unwrap()
            .to_string();
        assert!(line.contains("frozen for dehydration"), "{line}");
        if !shared {
            println!("freeze plan: {line}");
        }
    }

    // The binding: frozen keeps DATA; dehydrated removes it.
    let bindings = || {
        json!({"bindings": [
            {"type": "r2_bucket", "name": "DATA", "bucket_name": "tenant-a-data"},
            {"type": "d1", "name": "DB", "id": "db"}]})
    };
    let mut frozen_meta = bindings();
    data_plan::bind_dehydrate(&mut frozen_meta, Some(Binding::Frozen));
    let names = |m: &Value| -> Vec<String> {
        m["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&frozen_meta), ["DATA", "DB", "DEHYDRATE"]);
    assert_eq!(frozen_meta["bindings"][2]["text"], "frozen");
    let mut gone = bindings();
    data_plan::bind_dehydrate(&mut gone, Some(Binding::Dehydrated));
    assert_eq!(names(&gone), ["DB", "DEHYDRATE"]);
    assert_eq!(gone["bindings"][1]["text"], "dehydrated");
    let mut untouched = bindings();
    data_plan::bind_dehydrate(&mut untouched, None);
    assert_eq!(untouched, bindings());
}

/// Every outcome is counted: ok, missing, mismatch (length, SHA-256 or R2 key), lock_short (no
/// lock, or a retain-until under the minimum) and unreadable.
#[test]
fn data_dehydrate_verify_counts_every_outcome() {
    let key = "derived/mail/tenant-a/one.json";
    let s = sha("one");
    let min = dehydrate::MIN_RETENTION_DAYS;
    assert_eq!(min, 30);
    let classify = |h: Option<&B2Head>| dehydrate::classify(key, 3, &s, h, NOW, min);

    assert_eq!(classify(Some(&head(key, 3, &s, 90))), Outcome::Ok);
    assert_eq!(classify(Some(&head(key, 3, &s, 30))), Outcome::Ok);
    assert_eq!(classify(None), Outcome::Missing);
    assert_eq!(classify(Some(&head(key, 4, &s, 90))), Outcome::Mismatch);
    assert_eq!(
        classify(Some(&head(key, 3, &sha("two"), 90))),
        Outcome::Mismatch
    );
    assert_eq!(
        classify(Some(&head("derived/other", 3, &s, 90))),
        Outcome::Mismatch
    );
    // Retain-until under the minimum, or no active lock.
    assert_eq!(classify(Some(&head(key, 3, &s, 29))), Outcome::LockShort);
    let mut unlocked = head(key, 3, &s, 90);
    unlocked.lock_mode = None;
    assert_eq!(classify(Some(&unlocked)), Outcome::LockShort);
    let mut past = head(key, 3, &s, 90);
    past.retain_until = Some(iso(NOW - DAY));
    assert_eq!(classify(Some(&past)), Outcome::LockShort);
    // A longer minimum asked for by the run.
    assert_eq!(
        dehydrate::classify(key, 3, &s, Some(&head(key, 3, &s, 60)), NOW, 90),
        Outcome::LockShort
    );

    // ISO times as B2 sends them.
    assert_eq!(dehydrate::iso_ms("2026-12-01T00:00:00Z"), Some(NOW));
    assert_eq!(
        dehydrate::iso_ms("2026-12-01T00:00:00.250Z"),
        Some(NOW + 250)
    );
    assert_eq!(
        dehydrate::iso_ms(&iso(NOW + 31 * DAY)),
        Some(NOW + 31 * DAY)
    );
    assert_eq!(dehydrate::iso_ms("2026-12-01"), None);
    assert_eq!(dehydrate::iso_ms("2026-12-01T00:00:00+02:00"), None);

    // The SHA-256 from the key, from the checksum, or not known.
    let blob = pigeon_ingest::blob_key(&s);
    assert_eq!(dehydrate::known_sha(&blob, None), Some(s.clone()));
    assert_eq!(
        dehydrate::known_sha(key, Some(&s.to_uppercase())),
        Some(s.clone())
    );
    assert_eq!(dehydrate::known_sha(key, None), None);
    assert_eq!(
        dehydrate::known_sha("blobs/sha256/aa/bb/notahash", None),
        None
    );

    // One page counts each object once, by its outcome.
    let mut page = PageResults::new(0);
    for (i, outcome) in [
        Outcome::Ok,
        Outcome::Ok,
        Outcome::Missing,
        Outcome::Mismatch,
        Outcome::LockShort,
        Outcome::Unreadable,
    ]
    .into_iter()
    .enumerate()
    {
        let until = (outcome == Outcome::Ok).then_some(NOW + (40 + i as u64) * DAY);
        let line = (outcome != Outcome::Unreadable).then(|| {
            ManifestLine::new(
                &format!("derived/{i}"),
                10,
                &sha(&i.to_string()),
                None,
                BTreeMap::new(),
                NOW - i as u64,
            )
        });
        page.add(10, NOW - i as u64, outcome, until, line);
    }
    let (body, summary) = page.finish();
    assert_eq!(
        summary.counts,
        Counts {
            ok: 2,
            missing: 1,
            mismatch: 1,
            lock_short: 1,
            unreadable: 1,
            ..Counts::default()
        }
    );
    assert_eq!(summary.objects, 6);
    assert_eq!(summary.bytes, 60);
    assert_eq!(summary.newest_uploaded_ms, Some(NOW));
    assert_eq!(summary.min_retain_until_ms, Some(NOW + 40 * DAY));
    assert_eq!(summary.part.as_ref().unwrap().lines, 5);
    assert_eq!(body.unwrap().lines().count(), 5);
    assert!(!summary.counts.all_ok());
}

/// The bucket-level checks: a lifecycle rule that hides or deletes under `backup/` stops the
/// run, as does a `deleteFiles` (or bypass, or retention-change) right on the key; the
/// multipart-cancel rule, and rules elsewhere, do not.
#[test]
fn data_dehydrate_bucket_checks_stop_on_lifecycle_and_key_rights() {
    let bucket = "example-backup-bucket";
    let good = BucketChecks::of(PRIVATE_ACL, GOVERNANCE, &allowed(&[]), bucket, &json!([]));
    assert!(good.passed(), "{good:?}");
    let cancel = json!([{"fileNamePrefix": "", "daysFromUploadingToHiding": null,
        "daysFromHidingToDeleting": null, "daysFromStartingToCancelingUnfinishedLargeFiles": 7}]);
    assert!(BucketChecks::of(PRIVATE_ACL, GOVERNANCE, &allowed(&[]), bucket, &cancel).passed());
    let elsewhere = json!([{"fileNamePrefix": "scratch/", "daysFromUploadingToHiding": 1,
        "daysFromHidingToDeleting": 1}]);
    assert!(BucketChecks::of(PRIVATE_ACL, GOVERNANCE, &allowed(&[]), bucket, &elsewhere).passed());

    for rules in [
        json!([{"fileNamePrefix": "backup/", "daysFromUploadingToHiding": null,
            "daysFromHidingToDeleting": 1}]),
        json!([{"fileNamePrefix": "", "daysFromUploadingToHiding": 30}]),
        json!([{"fileNamePrefix": "backup/v1/abc", "daysFromHidingToDeleting": 2}]),
    ] {
        let checks = BucketChecks::of(PRIVATE_ACL, GOVERNANCE, &allowed(&[]), bucket, &rules);
        assert!(!checks.passed() && !checks.lifecycle, "{rules}");
        println!("lifecycle stop: {}", checks.problems.join("; "));
    }
    for right in ["deleteFiles", "bypassGovernance", "writeFileRetentions"] {
        let checks = BucketChecks::of(
            PRIVATE_ACL,
            GOVERNANCE,
            &allowed(&[right]),
            bucket,
            &json!([]),
        );
        assert!(!checks.passed() && !checks.key_rights, "{right}");
    }
    let public = PRIVATE_ACL.replace(
        "</AccessControlList>",
        "<Grant><Permission>READ</Permission></Grant></AccessControlList>",
    );
    assert!(!BucketChecks::of(&public, GOVERNANCE, &allowed(&[]), bucket, &json!([])).private);
    assert!(
        !BucketChecks::of(
            PRIVATE_ACL,
            "<ObjectLockConfiguration/>",
            &allowed(&[]),
            bucket,
            &json!([])
        )
        .governance
    );
    // A stopped run's report is not a proof.
    let checks = BucketChecks::of(
        PRIVATE_ACL,
        GOVERNANCE,
        &allowed(&["deleteFiles"]),
        bucket,
        &json!([]),
    );
    let stopped = report_of(
        &Totals::default(),
        checks.clone(),
        None,
        Some(checks.problems.join("; ")),
    );
    assert!(!stopped.verified());
}

fn report_of(
    totals: &Totals,
    checks: BucketChecks,
    manifest: Option<ManifestRef>,
    stopped: Option<String>,
) -> Report {
    Report {
        schema_version: 1,
        instance: "tenant-a".into(),
        generation: "1796000000000".into(),
        frozen_since_ms: NOW - DAY,
        requested_ms: 1_796_000_000_000,
        finished_ms: NOW,
        min_retention_days: 30,
        bucket_checks: checks,
        r2_objects: totals.objects,
        bytes: totals.bytes,
        counts: totals.counts,
        newest_uploaded_ms: totals.newest_uploaded_ms,
        min_retain_until_ms: totals.min_retain_until_ms,
        manifest,
        stopped,
    }
}

/// Two pages of `ok` objects with distinctive names, as the Data Worker writes them: each
/// page's part and summary, the totals carried page to page, and the index.
fn two_pages() -> (Vec<(String, dehydrate::PageSummary)>, Totals, Index) {
    let mut totals = Totals::default();
    let mut out = Vec::new();
    for page in 0..2u32 {
        let mut results = PageResults::new(page);
        for i in 0..3 {
            let key = format!("derived/secret-mailbox-name/{page}-{i}.eml");
            let bytes = format!("{page}-{i}");
            let mut meta = BTreeMap::new();
            meta.insert("subject-hash".to_string(), sha(&bytes)[..8].to_string());
            results.add(
                bytes.len() as u64,
                NOW - u64::from(page) * 1000 - i,
                Outcome::Ok,
                Some(NOW + 45 * DAY),
                Some(ManifestLine::new(
                    &key,
                    bytes.len() as u64,
                    &sha(&bytes),
                    Some("message/rfc822".into()),
                    meta,
                    NOW - u64::from(page) * 1000 - i,
                )),
            );
        }
        let (body, summary) = results.finish();
        totals = totals.with(&summary);
        out.push((body.unwrap(), summary));
    }
    let parts = out.iter().map(|(_, s)| s.part.clone().unwrap()).collect();
    let index = Index::new("1796000000000", parts, totals.clone());
    (out, totals, index)
}

/// The manifest parts carry one line per object with what a restore needs; each part's digest
/// is its bytes', and the index's digest covers every part in order.
#[test]
fn data_dehydrate_manifest_parts_and_index_digest_are_correct() {
    let (pages, totals, index) = two_pages();
    for (page, (body, summary)) in pages.iter().enumerate() {
        let part = summary.part.as_ref().unwrap();
        assert_eq!(part.name, format!("part-{page:05}.jsonl"));
        assert_eq!(part.sha256, sha(body));
        assert_eq!(part.lines, 3);
        for line in body.lines() {
            let parsed: ManifestLine = serde_json::from_str(line).unwrap();
            assert_eq!(
                parsed.b2,
                pigeon_ingest::datastore::backup_object_key(&parsed.key, &parsed.sha256)
            );
            assert_eq!(parsed.content_type.as_deref(), Some("message/rfc822"));
            assert_eq!(parsed.custom_metadata.len(), 1);
        }
        if page == 0 {
            println!("manifest line: {}", body.lines().next().unwrap());
        }
    }
    let mut text = String::new();
    for (body, s) in &pages {
        text.push_str(&format!(
            "{} {} 3\n",
            s.part.as_ref().unwrap().name,
            sha(body)
        ));
    }
    assert_eq!(index.digest, sha(&text));
    assert_eq!(index.digest, dehydrate::manifest_digest(&index.parts));
    assert_eq!(index.parts.len(), 2);
    assert_eq!(totals.counts.ok, 6);
    assert_eq!(totals.lines, 6);
    assert_eq!(
        dehydrate::manifest_prefix("1796000000000"),
        "backup/v1/manifests/1796000000000/"
    );
    println!("manifest index: {}", serde_json::to_string(&index).unwrap());
    // Reordering or changing a part changes the digest.
    let mut swapped = index.parts.clone();
    swapped.reverse();
    assert_ne!(dehydrate::manifest_digest(&swapped), index.digest);
}

/// Nothing the Jobs audit or a tool answer holds names an object: the page summaries, the
/// progress, the report and `data_dehydrate_status`.
#[test]
fn data_dehydrate_report_names_no_object() {
    let (pages, totals, index) = two_pages();
    let checks = BucketChecks::of(
        PRIVATE_ACL,
        GOVERNANCE,
        &allowed(&[]),
        "example-backup-bucket",
        &json!([]),
    );
    let manifest = ManifestRef {
        bucket: "example-backup-bucket".into(),
        index: format!("{}index.json", dehydrate::manifest_prefix("1796000000000")),
        parts: 2,
        digest: index.digest.clone(),
    };
    let report = report_of(&totals, checks.clone(), Some(manifest), None);
    assert!(report.verified());
    let progress = Progress {
        schema_version: 1,
        generation: "1796000000000".into(),
        pages_done: 2,
        totals: totals.clone(),
        bucket_checks: checks,
        updated_ms: NOW,
    };
    let rec = record(false, Some(frozen()));
    let run = Run {
        generation: "1796000000000".into(),
        requested_ms: 1_796_000_000_000,
        frozen_since_ms: NOW - DAY,
        min_retention_days: 30,
    };
    let answer = data_dehydrate::status_answer(&rec, Some(&run), Some(&progress), Some(&report));
    let mut written: Vec<String> = pages
        .iter()
        .map(|(_, s)| serde_json::to_string(s).unwrap())
        .collect();
    written.push(serde_json::to_string(&progress).unwrap());
    written.push(serde_json::to_string(&report).unwrap());
    written.push(answer.to_string());
    for text in &written {
        assert!(!text.contains("secret-mailbox-name"), "{text}");
        assert!(!text.contains(".eml"), "{text}");
    }
    // The manifest itself does name them, and stays in B2.
    assert!(pages[0].0.contains("secret-mailbox-name"));
    println!("verify report: {}", serde_json::to_string(&report).unwrap());
}

/// A page delivered again computes the same results from the same message: the totals carried
/// in the message never count a page twice, and a page a later delivery already finished is
/// skipped.
#[test]
fn data_dehydrate_resumed_check_does_not_double_count() {
    let (pages, totals, _) = two_pages();
    let first = Totals::default().with(&pages[0].1);
    // The page-1 message carries `first`; running page 1 twice gives the same totals.
    let once = first.with(&pages[1].1);
    let again = first.with(&pages[1].1);
    assert_eq!(once, again);
    assert_eq!(once, totals);
    assert_eq!(once.objects, 6);

    let progress = Progress {
        schema_version: 1,
        generation: "1796000000000".into(),
        pages_done: 1,
        totals: first.clone(),
        bucket_checks: BucketChecks::default(),
        updated_ms: NOW,
    };
    // Page 0 was done: a redelivery of it is skipped. Page 1 runs.
    assert!(dehydrate::already_done(Some(&progress), "1796000000000", 0));
    assert!(!dehydrate::already_done(
        Some(&progress),
        "1796000000000",
        1
    ));
    assert!(!dehydrate::already_done(
        Some(&progress),
        "1796000000001",
        0
    ));
    assert!(!dehydrate::already_done(None, "1796000000000", 0));

    // The page message round-trips with its totals, under the backup's inventory generation.
    let run = Run {
        generation: "1796000000000".into(),
        requested_ms: 1_796_000_000_000,
        frozen_since_ms: NOW - DAY,
        min_retention_days: 30,
    };
    let message = data_dehydrate::first_page("inventory-generation", &run);
    let text = serde_json::to_value(&message).unwrap();
    assert_eq!(text["pigeon_backup"], "verify");
    assert_eq!(text["page"], 0);
    let back: Message = serde_json::from_value(text).unwrap();
    assert_eq!(back.generation(), "inventory-generation");
    let next = Message::Verify {
        generation: "inventory-generation".into(),
        run: run.generation.clone(),
        page: 1,
        cursor: Some("opaque".into()),
        frozen_since_ms: run.frozen_since_ms,
        min_retention_days: 30,
        totals: first,
        bucket_checks: Some(BucketChecks::default()),
    };
    let back: Message = serde_json::from_str(&serde_json::to_string(&next).unwrap()).unwrap();
    let Message::Verify { totals, page, .. } = back else {
        unreachable!()
    };
    assert_eq!(page, 1);
    assert_eq!(totals.objects, 3);
}

/// `data_dehydrate_verify` runs only while frozen; `data_dehydrate_status` reports progress and
/// the report, and the record moves to verified only when the report proves every object of
/// the run that froze it, on both account kinds.
#[test]
fn data_dehydrate_verify_and_status() {
    for shared in [false, true] {
        let none = record(shared, None);
        let frozen_rec = record(shared, Some(frozen()));
        assert!(
            data_dehydrate::verify_refusal(&none)
                .unwrap()
                .contains("frozen first")
        );
        assert_eq!(data_dehydrate::verify_refusal(&frozen_rec), None);

        let (_, totals, index) = two_pages();
        let checks = BucketChecks::of(
            PRIVATE_ACL,
            GOVERNANCE,
            &allowed(&[]),
            "example-backup-bucket",
            &json!([]),
        );
        let manifest = ManifestRef {
            bucket: "example-backup-bucket".into(),
            index: format!("{}index.json", dehydrate::manifest_prefix("1796000000000")),
            parts: 2,
            digest: index.digest.clone(),
        };
        let report = report_of(&totals, checks.clone(), Some(manifest.clone()), None);
        let run = Run {
            generation: "1796000000000".into(),
            requested_ms: 1_796_000_000_000,
            frozen_since_ms: NOW - DAY,
            min_retention_days: 30,
        };
        let verified = data_dehydrate::verified_record(&frozen_rec, &run, &report).unwrap();
        let d = data_store::dehydrate(&verified).unwrap();
        assert_eq!(d.state, State::Verified);
        assert_eq!(
            d.report,
            Some(DehydrateReport {
                generation: "1796000000000".into(),
                digest: report.digest(),
                manifest: None
            })
        );
        assert_eq!(verified.version, frozen_rec.version);
        assert_eq!(
            data_store::dehydrate_system_problem(&frozen_rec, &verified),
            None
        );
        assert!(
            data_dehydrate::verify_refusal(&verified)
                .unwrap()
                .contains("verified")
        );

        // Not a proof: an object not ok, a stopped run, another freeze, another run.
        let mut short = totals.clone();
        short.counts.ok -= 1;
        short.counts.lock_short += 1;
        let not_ok = report_of(&short, checks.clone(), Some(manifest.clone()), None);
        assert!(data_dehydrate::verified_record(&frozen_rec, &run, &not_ok).is_none());
        let stopped = report_of(&totals, checks.clone(), None, Some("stopped".into()));
        assert!(data_dehydrate::verified_record(&frozen_rec, &run, &stopped).is_none());
        let refrozen = data_store::with_dehydrate(
            &frozen_rec,
            Some(Dehydrate {
                state: State::Frozen,
                since_ms: NOW,
                report: None,
            }),
        );
        assert!(data_dehydrate::verified_record(&refrozen, &run, &report).is_none());
        let other_run = Run {
            generation: "1796000000001".into(),
            ..run.clone()
        };
        assert!(data_dehydrate::verified_record(&frozen_rec, &other_run, &report).is_none());

        // The status answer: state, progress, totals, checks, manifest and report time.
        let progress = Progress {
            schema_version: 1,
            generation: run.generation.clone(),
            pages_done: 2,
            totals: totals.clone(),
            bucket_checks: checks.clone(),
            updated_ms: NOW,
        };
        let running = data_dehydrate::status_answer(&frozen_rec, Some(&run), Some(&progress), None);
        assert_eq!(running["state"], "frozen");
        assert_eq!(running["progress"]["pages_done"], 2);
        assert_eq!(running["progress"]["objects_checked"], 6);
        assert_eq!(running["report"], Value::Null);
        let answer =
            data_dehydrate::status_answer(&verified, Some(&run), Some(&progress), Some(&report));
        assert_eq!(answer["state"], "verified");
        assert_eq!(answer["totals"]["ok"], 6);
        assert_eq!(answer["totals"]["lock_short"], 0);
        assert_eq!(answer["bucket_checks"]["lifecycle"], true);
        assert_eq!(answer["manifest"]["digest"], index.digest);
        assert_eq!(answer["report"]["verified"], true);
        assert_eq!(answer["report"]["finished_ms"], NOW);
        if !shared {
            println!("data_dehydrate_status: {answer}");
        }
    }
}

/// The ledger once `instance`'s plan against `seen` was applied on top of `ledger`.
fn settle(instance: &Instance, seen: &SeenData, mut ledger: Ledger) -> Ledger {
    for step in data_plan::data_steps(instance, seen, &ledger, None)
        .iter()
        .filter(|s| s.changes())
    {
        plan::record(&mut ledger, step);
    }
    ledger
}

fn position(steps: &[Step], wanted: impl Fn(&Step) -> bool) -> usize {
    steps
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("{steps:#?}"))
}

fn stop(steps: &[Step]) -> String {
    steps
        .iter()
        .find_map(|s| match s {
            Step::Blocked { why } => Some(why.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no stop in {steps:#?}"))
}

/// `instance_plan` deletes the bucket only for a `verified` store whose report is the record's,
/// proves the backup and is fresh; in order: empty, delete, mark, the Worker without `DATA`.
/// A stale bucket or another report stops it; a stopped apply resumes; a dehydrated store's
/// plan then has nothing to do. Both account kinds.
#[test]
fn data_dehydrate_plan_deletes_only_a_verified_fresh_store() {
    for shared in [false, true] {
        let frozen_rec = record(shared, Some(frozen()));
        let (_, totals, index) = two_pages();
        let checks = BucketChecks::of(
            PRIVATE_ACL,
            GOVERNANCE,
            &allowed(&[]),
            "example-backup-bucket",
            &json!([]),
        );
        let manifest = ManifestRef {
            bucket: "example-backup-bucket".into(),
            index: format!("{}index.json", dehydrate::manifest_prefix("1796000000000")),
            parts: 2,
            digest: index.digest.clone(),
        };
        let report = report_of(&totals, checks.clone(), Some(manifest.clone()), None);
        let run = Run {
            generation: "1796000000000".into(),
            requested_ms: 1_796_000_000_000,
            frozen_since_ms: NOW - DAY,
            min_retention_days: 30,
        };
        let verified = data_dehydrate::verified_record(&frozen_rec, &run, &report).unwrap();
        let seen = ready();
        // The frozen Worker is deployed.
        let ledger = settle(&frozen_rec, &seen, deployed(&seen));
        let fresh = SeenData {
            dehydrate: Some(data_plan::SeenDehydrate {
                report: Some(report.clone()),
                objects: totals.objects,
                newest_uploaded_ms: totals.newest_uploaded_ms,
            }),
            ..seen.clone()
        };

        // Frozen: no deletion, whatever the bucket holds.
        let at_rest = data_plan::data_steps(&frozen_rec, &fresh, &ledger, None);
        assert!(
            !at_rest.iter().any(|s| matches!(
                s,
                Step::EmptyDataBucket { .. } | Step::DeleteDataBucket { .. }
            )),
            "{at_rest:#?}"
        );

        // Verified and fresh: the deletion, in order.
        let steps = data_plan::data_steps(&verified, &fresh, &ledger, None);
        assert!(!steps.iter().any(Step::stops), "{steps:#?}");
        let empty = position(&steps, |s| matches!(s, Step::EmptyDataBucket { .. }));
        let delete = position(&steps, |s| matches!(s, Step::DeleteDataBucket { .. }));
        let mark = position(&steps, |s| matches!(s, Step::MarkDehydrated { .. }));
        let unbind = position(&steps, |s| {
            matches!(
                s,
                Step::UploadDataWorker {
                    dehydrate: Some(Binding::Dehydrated),
                    ..
                }
            )
        });
        assert!(
            empty < delete && delete < mark && mark < unbind,
            "{steps:#?}"
        );
        let Step::EmptyDataBucket {
            bucket,
            objects,
            report: digest,
            manifest: manifest_digest,
            databases,
            resumes,
            ..
        } = &steps[empty]
        else {
            unreachable!()
        };
        assert_eq!(bucket, "tenant-a-data");
        assert_eq!(*objects, 6);
        assert_eq!(*digest, report.digest());
        assert_eq!(*manifest_digest, index.digest);
        assert_eq!(databases, &["tenant-a-data", "tenant-a-data-catalog"]);
        assert!(!resumes);
        assert!(
            !steps.iter().any(|s| matches!(
                s,
                Step::CreateBucket { .. } | Step::QueueBackupInventory { .. }
            )),
            "{steps:#?}"
        );
        let text = plan::describe(&steps)
            .into_iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        let line = &text[empty];
        assert!(
            line.contains("the B2 backup holds every object, verified at 2026-12-01T00:00:00Z"),
            "{line}"
        );
        assert!(
            line.contains(&format!("manifest digest {}", index.digest)),
            "{line}"
        );
        assert!(line.contains("6 objects"), "{line}");
        assert!(line.contains("are not in B2 and are kept"), "{line}");
        assert!(line.contains("shortest retain-until is 2027-"), "{line}");
        if !shared {
            for i in [empty, delete, mark, unbind] {
                println!("dehydrate plan step: {}", text[i]);
            }
        }

        // The approval binds the report, the count and newest upload, and the version.
        let digest_of = |i: &Instance, s: &[Step]| {
            plan::stable_digest(i, "00000000000000000000000000000001", s)
        };
        let base = digest_of(&verified, &steps);
        let mut later = verified.clone();
        later.version += 1;
        assert_ne!(digest_of(&later, &steps), base);
        let mut other_count = steps.clone();
        if let Step::EmptyDataBucket { objects, .. } = &mut other_count[empty] {
            *objects += 1;
        }
        assert_ne!(digest_of(&verified, &other_count), base);

        // Stale: another count, another newest upload; another report; none at all.
        for (objects, newest) in [
            (totals.objects + 1, totals.newest_uploaded_ms),
            (
                totals.objects,
                totals.newest_uploaded_ms.map(|ms| ms + 5_000),
            ),
        ] {
            let stale = SeenData {
                dehydrate: Some(data_plan::SeenDehydrate {
                    report: Some(report.clone()),
                    objects,
                    newest_uploaded_ms: newest,
                }),
                ..seen.clone()
            };
            let steps = data_plan::data_steps(&verified, &stale, &ledger, None);
            let why = stop(&steps);
            assert!(
                why.contains("changed since the backup was verified"),
                "{why}"
            );
            assert!(
                !steps
                    .iter()
                    .any(|s| matches!(s, Step::EmptyDataBucket { .. }))
            );
            if !shared && objects != totals.objects {
                println!("dehydrate plan stale: {why}");
            }
        }
        let mut other = report.clone();
        other.finished_ms += 1;
        let another = SeenData {
            dehydrate: Some(data_plan::SeenDehydrate {
                report: Some(other),
                objects: totals.objects,
                newest_uploaded_ms: totals.newest_uploaded_ms,
            }),
            ..seen.clone()
        };
        let why = stop(&data_plan::data_steps(&verified, &another, &ledger, None));
        assert!(
            why.contains("not the one the record was verified with"),
            "{why}"
        );
        let unread = SeenData {
            dehydrate: Some(data_plan::SeenDehydrate::default()),
            ..seen.clone()
        };
        let why = stop(&data_plan::data_steps(&verified, &unread, &ledger, None));
        assert!(why.contains("could not be read"), "{why}");

        // An apply that stopped while emptying resumes: fewer objects, none newer.
        let mut started = ledger.clone();
        plan::record(&mut started, &steps[empty]);
        let part = SeenData {
            dehydrate: Some(data_plan::SeenDehydrate {
                report: Some(report.clone()),
                objects: 2,
                newest_uploaded_ms: totals.newest_uploaded_ms,
            }),
            ..seen.clone()
        };
        let resumed = data_plan::data_steps(&verified, &part, &started, None);
        assert!(
            resumed.iter().any(|s| matches!(
                s,
                Step::EmptyDataBucket {
                    resumes: true,
                    objects: 2,
                    ..
                }
            )),
            "{resumed:#?}"
        );
        // Without the ledger's mark the same bucket is stale.
        let why = stop(&data_plan::data_steps(&verified, &part, &ledger, None));
        assert!(why.contains("changed since"), "{why}");
        // Stopped after the bucket was deleted: mark and unbind only, the bucket not created.
        for step in &steps[empty..=delete] {
            plan::record(&mut started, step);
        }
        let gone = SeenData {
            bucket_exists: false,
            dehydrate: Some(data_plan::SeenDehydrate {
                report: Some(report.clone()),
                objects: 0,
                newest_uploaded_ms: None,
            }),
            ..seen.clone()
        };
        let after = data_plan::data_steps(&verified, &gone, &started, None);
        assert!(!after.iter().any(Step::stops), "{after:#?}");
        assert!(
            after
                .iter()
                .any(|s| matches!(s, Step::MarkDehydrated { .. }))
        );
        assert!(!after.iter().any(|s| matches!(
            s,
            Step::CreateBucket { .. }
                | Step::EmptyDataBucket { .. }
                | Step::AddBucketNotification { .. }
        )));
        // A verified store whose bucket vanished without pigeon is not marked dehydrated.
        let why = stop(&data_plan::data_steps(&verified, &gone, &ledger, None));
        assert!(
            why.contains("is gone, and pigeon did not delete it"),
            "{why}"
        );

        // Applied: the record is dehydrated and its plan has nothing left to do.
        let mut done = ledger.clone();
        for step in steps.iter().filter(|s| s.changes()) {
            plan::record(&mut done, step);
        }
        assert_eq!(done.dehydrating, None);
        assert!(!done.buckets.contains(&"tenant-a-data".to_string()));
        let mut with_manifest = data_store::dehydrate(&verified).unwrap().clone();
        with_manifest.state = State::Dehydrated;
        if let Some(r) = &mut with_manifest.report {
            r.manifest = Some(manifest.clone());
        }
        let dehydrated = data_store::with_dehydrate(&verified, Some(with_manifest));
        assert_eq!(
            data_store::dehydrate_system_problem(&verified, &dehydrated),
            None
        );
        let gone = SeenData {
            bucket_exists: false,
            ..seen.clone()
        };
        let rest = data_plan::data_steps(&dehydrated, &gone, &done, None);
        // (The fixture's D1 records no migrations, so only those are planned.)
        assert!(
            rest.iter()
                .filter(|s| s.changes())
                .all(|s| matches!(s, Step::Migrate { .. })),
            "{rest:#?}"
        );
        assert!(!rest.iter().any(Step::stops), "{rest:#?}");
    }
}

/// A verified record, its proving report and the manifest, as a verify run leaves them.
fn verified_fixture(shared: bool) -> (Instance, Report, ManifestRef) {
    let (_, totals, index) = two_pages();
    let checks = BucketChecks::of(
        PRIVATE_ACL,
        GOVERNANCE,
        &allowed(&[]),
        "example-backup-bucket",
        &json!([]),
    );
    let manifest = ManifestRef {
        bucket: "example-backup-bucket".into(),
        index: format!("{}index.json", dehydrate::manifest_prefix("1796000000000")),
        parts: 2,
        digest: index.digest.clone(),
    };
    let report = report_of(&totals, checks, Some(manifest.clone()), None);
    let run = Run {
        generation: "1796000000000".into(),
        requested_ms: 1_796_000_000_000,
        frozen_since_ms: NOW - DAY,
        min_retention_days: 30,
    };
    let verified =
        data_dehydrate::verified_record(&record(shared, Some(frozen())), &run, &report).unwrap();
    (verified, report, manifest)
}

fn dehydrated_of(verified: &Instance, manifest: &ManifestRef) -> Instance {
    let mut d = data_store::dehydrate(verified).unwrap().clone();
    d.state = State::Dehydrated;
    if let Some(r) = &mut d.report {
        r.manifest = Some(manifest.clone());
    }
    data_store::with_dehydrate(verified, Some(d))
}

/// Retiring a dedicated instance with a Data store: its objects go only with a verified, fresh
/// B2 copy, or with `discard_data`; a store with no backup likewise; a dehydrated one retires
/// as before; an empty bucket needs neither. B2 is listed as kept, never touched.
#[test]
fn data_dehydrate_retire_needs_a_verified_copy_or_discard_data() {
    use pigeon_capabilities::instances::retire::{
        self, DataCopy, Seen, SeenBucket, SeenData, SeenWorker, Step as R,
    };
    let (verified, report, manifest) = verified_fixture(false);
    let frozen_rec = record(false, Some(frozen()));
    let ledger = Ledger {
        workers: vec![("tenant-a-data".into(), "d".into())],
        buckets: vec!["tenant-a-data".into()],
        databases: vec!["tenant-a-data".into(), "tenant-a-data-catalog".into()],
        ..Ledger::default()
    };
    let seen = |objects: u64, exists: bool| Seen {
        account_id: Some("00000000000000000000000000000001".into()),
        workers: vec![SeenWorker {
            name: "tenant-a-data".into(),
            exists: true,
            workers_dev: Some(true),
        }],
        buckets: vec![SeenBucket {
            name: "tenant-a-data".into(),
            jurisdiction: None,
            exists,
            objects,
            more: false,
        }],
        linked: true,
        ..Seen::default()
    };
    let fresh = SeenData {
        report: Some(report.clone()),
        newest_uploaded_ms: report.newest_uploaded_ms,
    };
    let lines = |steps: &[R]| {
        retire::describe(steps)
            .into_iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let stop_of = |steps: &[R]| {
        steps
            .iter()
            .find_map(|s| match s {
                R::Blocked { why } => Some(why.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{steps:#?}"))
    };
    let empties = |steps: &[R]| -> Option<Option<DataCopy>> {
        steps.iter().find_map(|s| match s {
            R::EmptyBucket { data, .. } => Some(data.clone()),
            _ => None,
        })
    };

    // Not verified: the plan stops, naming both ways on.
    for (instance, data) in [
        (&frozen_rec, SeenData::default()),
        (&record(false, None), SeenData::default()),
    ] {
        let steps = retire::plan_with(instance, &seen(6, true), &ledger, &[], false, &data, false);
        let why = stop_of(&steps);
        assert!(
            why.contains(
                "verify the backup first (`data_dehydrate_verify`), or pass \
                          `discard_data: true` to delete Data with no verified copy"
            ),
            "{why}"
        );
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, R::EmptyBucket { .. } | R::DeleteBucket { .. }))
        );
    }
    println!(
        "retire unverified: {}",
        lines(&retire::plan_with(
            &frozen_rec,
            &seen(6, true),
            &ledger,
            &[],
            false,
            &SeenData::default(),
            false
        ))
        .join("\n  ")
    );
    // discard_data deletes it, and says so.
    let steps = retire::plan_with(
        &frozen_rec,
        &seen(6, true),
        &ledger,
        &[],
        false,
        &SeenData::default(),
        true,
    );
    assert!(!steps.iter().any(R::stops), "{steps:#?}");
    assert_eq!(empties(&steps), Some(Some(DataCopy::Discarded)));
    println!("retire discard_data:\n  {}", lines(&steps).join("\n  "));

    // Verified and fresh: the deletion is the plan's Data step, with its proof.
    let steps = retire::plan_with(
        &verified,
        &seen(6, true),
        &ledger,
        &[],
        false,
        &fresh,
        false,
    );
    assert!(!steps.iter().any(R::stops), "{steps:#?}");
    let Some(Some(DataCopy::Verified {
        report: digest,
        manifest: m,
        ..
    })) = empties(&steps)
    else {
        panic!("{steps:#?}")
    };
    assert_eq!(digest, report.digest());
    assert_eq!(m, manifest.digest);
    let text = lines(&steps);
    assert!(text.iter().any(|l| l.contains(
        "the B2 backup holds every object, verified at 2026-12-01T00:00:00Z, manifest digest"
    )));
    // B2 is kept: the bucket, the key slot, the manifest.
    for kept in [
        "keep B2 backup bucket example-backup-bucket: the B2 backup is kept, manifest",
        "keep B2 key slot DATA_B2_TENANT_A_DATA",
        "keep B2 manifest backup/v1/manifests/1796000000000/index.json",
    ] {
        assert!(
            text.iter().any(|l| l.starts_with(kept)),
            "{kept}: {text:#?}"
        );
    }
    println!("retire verified:\n  {}", text.join("\n  "));
    // Stale, or a report the record does not name: stops.
    let steps = retire::plan_with(
        &verified,
        &seen(7, true),
        &ledger,
        &[],
        false,
        &fresh,
        false,
    );
    assert!(stop_of(&steps).contains("no verified B2 copy"));
    let mut other = report.clone();
    other.finished_ms += 1;
    let foreign = SeenData {
        report: Some(other),
        ..fresh.clone()
    };
    let steps = retire::plan_with(
        &verified,
        &seen(6, true),
        &ledger,
        &[],
        false,
        &foreign,
        false,
    );
    assert!(stop_of(&steps).contains("no verified B2 copy"));

    // Dehydrated: the bucket is gone; it retires as today and lists the B2 backup as kept.
    let dehydrated = dehydrated_of(&verified, &manifest);
    let steps = retire::plan_with(
        &dehydrated,
        &seen(0, false),
        &ledger,
        &[],
        false,
        &SeenData::default(),
        false,
    );
    assert!(!steps.iter().any(R::stops), "{steps:#?}");
    let text = lines(&steps);
    assert!(text.iter().any(|l| l.contains(&format!(
        "the B2 backup is kept, manifest {}",
        manifest.digest
    ))));
    println!("retire dehydrated:\n  {}", text.join("\n  "));

    // No backup at all: the same stop, unless discarded.
    let mut bare = serde_json::to_value(record(false, None)).unwrap();
    bare["data"].as_object_mut().unwrap().remove("backup");
    let bare: Instance = serde_json::from_value(bare).unwrap();
    let steps = retire::plan_with(
        &bare,
        &seen(6, true),
        &ledger,
        &[],
        false,
        &SeenData::default(),
        false,
    );
    let why = stop_of(&steps);
    assert!(why.contains("the store has no B2 backup"), "{why}");
    println!("retire no backup: {why}");
    assert!(!lines(&steps).iter().any(|l| l.contains("B2 backup bucket")));
    let steps = retire::plan_with(
        &bare,
        &seen(6, true),
        &ledger,
        &[],
        false,
        &SeenData::default(),
        true,
    );
    assert_eq!(empties(&steps), Some(Some(DataCopy::Discarded)));
    // An empty bucket holds nothing to lose.
    let steps = retire::plan_with(
        &bare,
        &seen(0, true),
        &ledger,
        &[],
        false,
        &SeenData::default(),
        false,
    );
    assert!(!steps.iter().any(R::stops), "{steps:#?}");
    assert!(steps.iter().any(|s| matches!(s, R::DeleteBucket { .. })));
}

/// A bucket too large to count or empty in one call: the plan counts one list page (to the end
/// only for a verified Data store's freshness check), says so, and the apply's step sets a
/// lifecycle rule and waits at that step. A small bucket's step is as before, byte for byte, so
/// approvals of plans made before keep their digest.
#[test]
fn data_dehydrate_retire_counts_a_large_bucket_one_page_and_empties_it_by_lifecycle() {
    use pigeon_capabilities::instances::retire::{
        self, DataCopy, Seen, SeenBucket, SeenData, Step as R,
    };
    use pigeon_capabilities::instances::tenancy::retiring as tenant;
    let (verified, _, _) = verified_fixture(false);
    let frozen_rec = record(false, Some(frozen()));
    let bare = record(false, None);

    // Counted to the end only for the store's bucket while verified.
    assert!(retire::exact_count(&verified, "tenant-a-data"));
    assert!(!retire::exact_count(&verified, "tenant-a-site"));
    assert!(!retire::exact_count(&frozen_rec, "tenant-a-data"));
    assert!(!retire::exact_count(&bare, "tenant-a-data"));

    let ledger = Ledger {
        buckets: vec!["tenant-a-data".into()],
        ..Ledger::default()
    };
    let seen = |objects: u64, more: bool| Seen {
        account_id: Some("00000000000000000000000000000001".into()),
        buckets: vec![SeenBucket {
            name: "tenant-a-data".into(),
            jurisdiction: None,
            exists: true,
            objects,
            more,
        }],
        ..Seen::default()
    };
    let plan = |s: &Seen, discard| {
        retire::plan_with(&bare, s, &ledger, &[], false, &SeenData::default(), discard)
    };

    // A store with more than a page and no verified copy still stops without discard_data.
    let steps = plan(&seen(1000, true), false);
    assert!(steps.iter().any(R::stops), "{steps:#?}");

    let steps = plan(&seen(1000, true), true);
    assert!(!steps.iter().any(R::stops), "{steps:#?}");
    let empty = steps
        .iter()
        .find(|s| matches!(s, R::EmptyBucket { .. }))
        .expect("an empty step");
    assert!(matches!(
        empty,
        R::EmptyBucket {
            objects: 1000,
            more: true,
            data: Some(DataCopy::Discarded),
            ..
        }
    ));
    let line = retire::describe(std::slice::from_ref(empty))[0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        line.starts_with("delete every object in R2 bucket tenant-a-data (more than 1000)"),
        "{line}"
    );
    assert!(line.contains("lifecycle rule"), "{line}");
    assert!(
        line.contains("discarded, as asked (discard_data)"),
        "{line}"
    );
    assert!(serde_json::to_value(empty).unwrap()["more"] == json!(true));
    // The flag is part of what the approval binds.
    let small = plan(&seen(1000, false), true);
    assert_ne!(
        retire::digest(&bare, Some("00000000000000000000000000000001"), &steps),
        retire::digest(&bare, Some("00000000000000000000000000000001"), &small)
    );

    // A bucket within one page: the step and its text as before, with no `more` key.
    let empty = small
        .iter()
        .find(|s| matches!(s, R::EmptyBucket { .. }))
        .unwrap();
    let value = serde_json::to_value(empty).unwrap();
    assert!(value.get("more").is_none(), "{value}");
    let back: R = serde_json::from_value(value).unwrap();
    assert_eq!(&back, empty);
    assert_eq!(
        retire::empty_text("tenant-a-data", 6, false),
        "delete the 6 objects in R2 bucket tenant-a-data"
    );

    // The tenant's step carries the same flag and text.
    let t = tenant::Step::EmptyBucket {
        name: "tenant-a-data".into(),
        jurisdiction: None,
        objects: 1000,
        more: true,
        proof: "claim".into(),
        data: None,
    };
    let line = tenant::describe(std::slice::from_ref(&t))[0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        line.starts_with("delete every object in R2 bucket tenant-a-data (more than 1000)"),
        "{line}"
    );

    // The rule the apply sets: every object a day old, the bucket's other rules kept.
    use pigeon_core::r2;
    let others = json!([{ "id": "multipart", "enabled": true, "conditions": { "prefix": "" } }]);
    let set = r2::with_expiry_rule(&others, r2::RETIRE_EXPIRY_RULE, "", r2::RETIRE_EXPIRY_SECS);
    let rules = &set["rules"];
    assert_eq!(rules.as_array().unwrap().len(), 2);
    assert!(r2::has_expiry_rule(
        rules,
        r2::RETIRE_EXPIRY_RULE,
        "",
        r2::RETIRE_EXPIRY_SECS
    ));
    assert!(!r2::has_expiry_rule(
        &others,
        r2::RETIRE_EXPIRY_RULE,
        "",
        r2::RETIRE_EXPIRY_SECS
    ));
}

/// The same for a shared account tenant: its own Data bucket only with a verified copy or
/// `discard_data`, and its B2 key slot kept, never deleted.
#[test]
fn data_dehydrate_tenant_retire_needs_a_verified_copy_or_discard_data() {
    use pigeon_capabilities::instances::retire::{DataCopy, SeenBucket, SeenData, SeenWorker};
    use pigeon_capabilities::instances::tenancy::retiring::{
        Seen, SeenNamed, Step as T, describe, plan_with,
    };
    use pigeon_capabilities::instances::tenancy::{Claim, Group, Kind, Resource};
    let account = "00000000000000000000000000000001";
    let (verified, report, manifest) = verified_fixture(true);
    let mut group = Group::new(account.into());
    group.members.insert("tenant-a".into());
    for (kind, id, provider) in [
        (Kind::Worker, "tenant-a-data", None),
        (Kind::Bucket, "tenant-a-data", None),
        (Kind::Secret, "DATA_B2_TENANT_A_DATA", Some("secret-1")),
    ] {
        group.claims.push(Claim {
            resource: Resource {
                kind,
                id: id.into(),
            },
            owner: "tenant-a".into(),
            provider_id: provider.map(str::to_string),
        });
    }
    let ledger = Ledger {
        workers: vec![("tenant-a-data".into(), "d".into())],
        buckets: vec!["tenant-a-data".into()],
        ..Ledger::default()
    };
    let seen = |objects: u64| Seen {
        provider_read: true,
        linked: true,
        workers: vec![SeenWorker {
            name: "tenant-a-data".into(),
            exists: true,
            workers_dev: Some(false),
        }],
        buckets: vec![SeenBucket {
            name: "tenant-a-data".into(),
            jurisdiction: None,
            exists: true,
            objects,
            more: false,
        }],
        secrets: vec![SeenNamed {
            name: "DATA_B2_TENANT_A_DATA".into(),
            id: Some("secret-1".into()),
        }],
        ..Seen::default()
    };
    let fresh = SeenData {
        report: Some(report.clone()),
        newest_uploaded_ms: report.newest_uploaded_ms,
    };
    let frozen_rec = record(true, Some(frozen()));
    let plan = |i: &Instance, objects, data: &SeenData, discard| {
        plan_with(
            i,
            Some(&group),
            &ledger,
            &seen(objects),
            &[],
            false,
            data,
            discard,
        )
    };
    let text = |steps: &[T]| {
        describe(steps)
            .into_iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    let steps = plan(&frozen_rec, 6, &SeenData::default(), false);
    let lines = text(&steps);
    assert!(
        lines.iter().any(|l| l.starts_with("stop: ")
            && l.contains("or pass `discard_data: true` to delete Data with no verified copy")),
        "{lines:#?}"
    );
    assert!(!steps.iter().any(|s| matches!(s, T::EmptyBucket { .. })));

    let steps = plan(&frozen_rec, 6, &SeenData::default(), true);
    assert!(!steps.iter().any(T::stops), "{:#?}", text(&steps));
    assert!(steps.iter().any(|s| matches!(
        s,
        T::EmptyBucket {
            data: Some(DataCopy::Discarded),
            ..
        }
    )));

    let steps = plan(&verified, 6, &fresh, false);
    assert!(!steps.iter().any(T::stops), "{:#?}", text(&steps));
    assert!(steps.iter().any(|s| matches!(
        s,
        T::EmptyBucket {
            data: Some(DataCopy::Verified { .. }),
            ..
        }
    )));
    // Its B2 key slot is kept, never deleted, though the tenant claims it.
    assert!(!steps.iter().any(|s| matches!(s, T::DeleteSecret { .. })));
    let lines = text(&steps);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("keep B2 key slot DATA_B2_TENANT_A_DATA"))
    );
    assert!(lines.iter().any(|l| l.starts_with("keep B2 manifest")));
    println!("tenant retire verified:\n  {}", lines.join("\n  "));

    let steps = plan(&verified, 7, &fresh, false);
    assert!(steps.iter().any(T::stops));

    let dehydrated = dehydrated_of(&verified, &manifest);
    let mut gone = seen(0);
    gone.buckets[0].exists = false;
    let steps = plan_with(
        &dehydrated,
        Some(&group),
        &ledger,
        &gone,
        &[],
        false,
        &SeenData::default(),
        false,
    );
    assert!(!steps.iter().any(T::stops), "{:#?}", text(&steps));
    assert!(text(&steps).iter().any(|l| l.contains(&format!(
        "the B2 backup is kept, manifest {}",
        manifest.digest
    ))));
}

/// A large object's bytes: `size` of a pattern no block repeats in.
fn large_bytes(size: u64) -> Vec<u8> {
    (0..size)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 7) as u8)
        .collect()
}

fn candidate<'a>(key: &'a str, etag: &'a str, size: u64) -> Candidate<'a> {
    Candidate {
        key,
        etag,
        size,
        checksum: None,
        head_failed: false,
    }
}

/// One `VerifyLarge` delivery as the Data Worker runs it: the message read back from JSON, its
/// next range streamed through the hasher in uneven chunks, and the message it sends next.
fn deliver(message: &Message, bytes: &[u8]) -> Message {
    let text = serde_json::to_string(message).unwrap();
    let Message::VerifyLarge {
        generation,
        run,
        page,
        cursor,
        frozen_since_ms,
        min_retention_days,
        totals,
        bucket_checks,
        mut hashing,
    } = serde_json::from_str(&text).unwrap()
    else {
        panic!("not a VerifyLarge message")
    };
    let (offset, length) = hashing.next_range().unwrap();
    let range = &bytes[offset as usize..(offset + length) as usize];
    let mut hasher = hashing.hasher();
    // R2 streams chunks of any size: never a whole number of SHA-256 blocks here.
    for chunk in range.chunks(65_537) {
        let (a, b) = chunk.split_at(chunk.len().min(13));
        hasher.update(a).unwrap();
        hasher.update(b).unwrap();
    }
    hashing.range_read(hasher).unwrap();
    Message::VerifyLarge {
        generation,
        run,
        page,
        cursor,
        frozen_since_ms,
        min_retention_days,
        totals,
        bucket_checks,
        hashing,
    }
}

fn large_message(hashing: LargeHashing) -> Message {
    Message::VerifyLarge {
        generation: "inventory-generation".into(),
        run: "1796000000000".into(),
        page: 0,
        cursor: None,
        frozen_since_ms: NOW - DAY,
        min_retention_days: 30,
        totals: Totals::default(),
        bucket_checks: Some(BucketChecks::default()),
        hashing,
    }
}

fn hashing_of(message: &Message) -> &LargeHashing {
    let Message::VerifyLarge { hashing, .. } = message else {
        panic!("not a VerifyLarge message")
    };
    hashing
}

/// An object over 16 MiB whose SHA-256 is in neither its key nor its checksum is hashed on its
/// own queue messages, then comes out `ok` against a matching B2 copy, with a manifest line;
/// with no B2 copy it is `missing`, never `unreadable`.
#[test]
fn data_dehydrate_large_object_is_hashed_on_its_own_messages() {
    let size = dehydrate::HASH_MAX_BYTES + 1000;
    let bytes = large_bytes(size);
    let want = pigeon_ingest::datastore::sha256_hex(&bytes);
    let key = "derived/video/tenant-a/large.mov";
    let small = pigeon_ingest::blob_key(&sha("small"));
    let objects = [candidate(&small, "e0", 5), candidate(key, "e1", size)];

    // The page defers: nothing is checked or written yet.
    let PageStep::Defer(hashing) = dehydrate::page_step(&objects, &[]) else {
        panic!("a large object without a known SHA-256 must be deferred")
    };
    assert_eq!(hashing.pending.len(), 1);
    assert_eq!(hashing.pending[0].key, key);
    assert_eq!(
        hashing.next_range(),
        Some((0, size.min(dehydrate::LARGE_HASH_STEP_BYTES)))
    );
    let mut message = large_message(hashing);
    let mut deliveries = 0;
    while !hashing_of(&message).done() {
        message = deliver(&message, &bytes);
        deliveries += 1;
    }
    assert_eq!(deliveries, 1);
    let hashed = hashing_of(&message).hashed.clone();
    assert_eq!(hashed.len(), 1);
    assert_eq!(hashed[0].sha256.as_deref(), Some(want.as_str()));
    // What the queue carries names no B2 bucket or URL, and the audit gets none of it.
    let text = serde_json::to_value(&message).unwrap();
    assert_eq!(text["pigeon_backup"], "verify_large");

    // The page runs again with the result: every SHA-256 known.
    let PageStep::Check(sources) = dehydrate::page_step(&objects, &hashed) else {
        panic!("the page must run once every deferred object has a result")
    };
    assert_eq!(sources[0], ShaSource::Known(sha("small")));
    assert_eq!(sources[1], ShaSource::Known(want.clone()));

    for (copy, outcome) in [
        (Some(head(key, size, &want, 90)), Outcome::Ok),
        (None, Outcome::Missing),
    ] {
        let mut page = PageResults::new(0);
        let got = dehydrate::classify(key, size, &want, copy.as_ref(), NOW, 30);
        assert_eq!(got, outcome);
        let line = ManifestLine::new(key, size, &want, None, BTreeMap::new(), NOW);
        assert_eq!(
            line.b2,
            pigeon_ingest::datastore::backup_object_key(key, &want)
        );
        page.add(
            size,
            NOW,
            got,
            copy.as_ref().and_then(|h| h.locked_until_ms()),
            Some(line),
        );
        let (body, summary) = page.finish();
        assert_eq!(summary.counts.unreadable, 0);
        assert_eq!(summary.part.unwrap().lines, 1);
        assert!(body.unwrap().contains(&want));
        if outcome == Outcome::Ok {
            assert!(summary.counts.all_ok());
        } else {
            assert_eq!(summary.counts.missing, 1);
        }
    }
}

/// Hashing across deliveries: each nonterminal range checkpoints at a block boundary and the
/// last finishes, giving the object's SHA-256 for any chunking; a range that read short is
/// `r2_read_failed`.
#[test]
fn data_dehydrate_large_hash_checkpoints_between_ranges() {
    let bytes = large_bytes(3 * 4096 + 77);
    let want = pigeon_ingest::datastore::sha256_hex(&bytes);
    let mut digest = pigeon_ingest::backup_digest::BackupDigest::default();
    for range in [&bytes[..4096], &bytes[4096..8192 + 4096]] {
        let mut hasher = dehydrate::RangeHasher::new(digest.clone());
        for chunk in range.chunks(100) {
            hasher.update(chunk).unwrap();
        }
        digest = hasher.checkpoint().unwrap();
    }
    let mut hasher = dehydrate::RangeHasher::new(digest);
    for chunk in bytes[3 * 4096..].chunks(7) {
        hasher.update(chunk).unwrap();
    }
    assert_eq!(hasher.finish().unwrap(), want);
    // A checkpoint mid-block is refused.
    let mut odd = dehydrate::RangeHasher::new(Default::default());
    odd.update(&bytes[..100]).unwrap();
    assert!(odd.checkpoint().is_none());

    // A short read: the object changed, and is r2_read_failed, not hashed.
    let size = dehydrate::HASH_MAX_BYTES + 1;
    let objects = [candidate("derived/a.bin", "e1", size)];
    let PageStep::Defer(mut hashing) = dehydrate::page_step(&objects, &[]) else {
        panic!()
    };
    let mut hasher = hashing.hasher();
    hasher.update(&bytes[..10]).unwrap();
    hashing.range_read(hasher).unwrap();
    assert!(hashing.done());
    assert_eq!(hashing.hashed[0].sha256, None);
    assert_eq!(
        dehydrate::page_step(&objects, &hashing.hashed),
        PageStep::Check(vec![ShaSource::Unreadable(UnreadableReason::R2ReadFailed)])
    );
}

/// Over the new maximum an object is not hashed at all: `unreadable`, `too_large_unhashed`.
/// At the maximum it is deferred. A failed R2 `HEAD` is `r2_read_failed`, a failed B2 `HEAD`
/// `b2_head_failed`; `unreadable` stays their sum, in the page, the totals, the report and the
/// status, and none names an object.
#[test]
fn data_dehydrate_unreadable_counts_why() {
    assert_eq!(dehydrate::LARGE_HASH_MAX_BYTES, 10_000 * 16 * 1024 * 1024);
    let max = dehydrate::LARGE_HASH_MAX_BYTES;
    let too_large = candidate("derived/secret-archive.zip", "e1", max + 1);
    assert_eq!(
        dehydrate::sha_source(&too_large, &[]),
        ShaSource::Unreadable(UnreadableReason::TooLargeUnhashed)
    );
    assert_eq!(
        dehydrate::sha_source(&candidate("derived/at-max.zip", "e1", max), &[]),
        ShaSource::Defer
    );
    // Its R2 checksum or content-addressed key still gives the SHA-256 of any size.
    let s = sha("big");
    let mut checked = too_large;
    checked.checksum = Some(&s);
    assert_eq!(
        dehydrate::sha_source(&checked, &[]),
        ShaSource::Known(s.clone())
    );
    let mut gone = candidate("derived/gone.txt", "e1", 10);
    gone.head_failed = true;
    assert_eq!(
        dehydrate::sha_source(&gone, &[]),
        ShaSource::Unreadable(UnreadableReason::R2ReadFailed)
    );
    // A page of only these needs no deferral.
    assert!(matches!(
        dehydrate::page_step(&[too_large, gone], &[]),
        PageStep::Check(_)
    ));

    let mut page = PageResults::new(0);
    page.add_unreadable(max + 1, NOW, UnreadableReason::TooLargeUnhashed);
    page.add_unreadable(10, NOW, UnreadableReason::R2ReadFailed);
    page.add_unreadable(10, NOW, UnreadableReason::B2HeadFailed);
    page.add_unreadable(10, NOW, UnreadableReason::B2HeadFailed);
    page.add(
        3,
        NOW,
        Outcome::Ok,
        Some(NOW + 40 * DAY),
        Some(ManifestLine::new(
            "derived/ok.txt",
            3,
            &sha("ok"),
            None,
            BTreeMap::new(),
            NOW,
        )),
    );
    let (_, summary) = page.finish();
    let reasons = UnreadableByReason {
        too_large_unhashed: 1,
        r2_read_failed: 1,
        b2_head_failed: 2,
    };
    assert_eq!(summary.counts.unreadable, 4);
    assert_eq!(summary.counts.unreadable_by_reason, reasons);
    assert_eq!(summary.part.as_ref().unwrap().lines, 1);
    let totals = Totals::default().with(&summary).with(&summary);
    assert_eq!(totals.counts.unreadable, 8);
    assert_eq!(totals.counts.unreadable_by_reason.b2_head_failed, 4);
    assert_eq!(
        totals.counts.unreadable,
        totals.counts.unreadable_by_reason.total()
    );

    let report = report_of(&totals, BucketChecks::default(), None, None);
    let text = serde_json::to_string(&report).unwrap();
    assert!(
        text.contains(r#""unreadable_by_reason":{"too_large_unhashed":2,"r2_read_failed":2,"b2_head_failed":4}"#),
        "{text}"
    );
    let back: Report = serde_json::from_str(&text).unwrap();
    assert_eq!(back, report);
    assert!(!report.verified());

    let rec = record(false, Some(frozen()));
    let run = Run {
        generation: "1796000000000".into(),
        requested_ms: 1_796_000_000_000,
        frozen_since_ms: NOW - DAY,
        min_retention_days: 30,
    };
    let answer = data_dehydrate::status_answer(&rec, Some(&run), None, Some(&report));
    assert_eq!(answer["totals"]["unreadable"], 8);
    assert_eq!(
        answer["totals"]["unreadable_by_reason"],
        json!({"too_large_unhashed": 2, "r2_read_failed": 2, "b2_head_failed": 4})
    );
    assert!(
        answer["notes"][0]
            .as_str()
            .unwrap()
            .contains("unreadable_by_reason")
    );
    for text in [
        serde_json::to_string(&summary).unwrap(),
        text,
        answer.to_string(),
    ] {
        assert!(!text.contains("secret-archive"), "{text}");
    }
}

/// A `VerifyLarge` message delivered again reads the same range from the same checkpoint and
/// sends the same next message; the page counts each deferred object once, however many
/// deliveries hashed it. An object that could not be read on the last attempt is
/// `r2_read_failed` and the run goes on.
#[test]
fn data_dehydrate_retried_large_hash_does_not_double_count() {
    let size = dehydrate::HASH_MAX_BYTES + 64;
    let bytes = large_bytes(size);
    let objects = [
        candidate("derived/a.bin", "ea", size),
        candidate("derived/b.bin", "eb", size),
    ];
    let PageStep::Defer(hashing) = dehydrate::page_step(&objects, &[]) else {
        panic!()
    };
    let first = large_message(hashing);
    let once = deliver(&first, &bytes);
    let again = deliver(&first, &bytes);
    assert_eq!(
        serde_json::to_string(&once).unwrap(),
        serde_json::to_string(&again).unwrap()
    );
    assert_eq!(hashing_of(&once).hashed.len(), 1);
    assert_eq!(hashing_of(&once).pending.len(), 1);

    // The second object fails on its last attempt: no SHA-256, and hashing is done.
    let mut hashing = hashing_of(&once).clone();
    hashing.fail_current();
    assert!(hashing.done());
    // Failing again with nothing pending changes nothing.
    let before = hashing.clone();
    hashing.fail_current();
    assert_eq!(hashing, before);

    let PageStep::Check(sources) = dehydrate::page_step(&objects, &hashing.hashed) else {
        panic!()
    };
    let want = pigeon_ingest::datastore::sha256_hex(&bytes);
    assert_eq!(
        sources,
        vec![
            ShaSource::Known(want.clone()),
            ShaSource::Unreadable(UnreadableReason::R2ReadFailed)
        ]
    );
    // The page, run (twice, as a redelivery would), counts two objects, once each.
    let run_page = || {
        let mut page = PageResults::new(0);
        page.add(
            size,
            NOW,
            Outcome::Ok,
            Some(NOW + 40 * DAY),
            Some(ManifestLine::new(
                "derived/a.bin",
                size,
                &want,
                None,
                BTreeMap::new(),
                NOW,
            )),
        );
        page.add_unreadable(size, NOW, UnreadableReason::R2ReadFailed);
        page.finish().1
    };
    let totals = Totals::default().with(&run_page());
    assert_eq!(totals, Totals::default().with(&run_page()));
    assert_eq!(totals.objects, 2);
    assert_eq!(totals.counts.ok, 1);
    assert_eq!(totals.counts.unreadable_by_reason.r2_read_failed, 1);
    assert_eq!(totals.lines, 1);
}

/// A page with a deferred object pending neither checks nor finishes: it defers until every
/// deferred object has a result for the very version listed (a result for another ETag or
/// size does not count).
#[test]
fn data_dehydrate_run_waits_for_deferred_objects() {
    let size = dehydrate::HASH_MAX_BYTES + 1;
    let objects = [
        candidate("derived/a.bin", "ea", size),
        candidate("derived/b.bin", "eb", size),
    ];
    let PageStep::Defer(mut hashing) = dehydrate::page_step(&objects, &[]) else {
        panic!()
    };
    hashing.fail_current();
    assert!(!hashing.done());
    // One of two has a result: the page still defers, with only the other pending.
    let PageStep::Defer(next) = dehydrate::page_step(&objects, &hashing.hashed) else {
        panic!("the page must not run while an object is pending")
    };
    assert_eq!(next.pending.len(), 1);
    assert_eq!(next.pending[0].key, "derived/b.bin");
    assert_eq!(next.hashed.len(), 1);

    // A result for another version of the object is not this one's.
    let mut stale = hashing.hashed.clone();
    stale[0].etag = "other".into();
    let PageStep::Defer(again) = dehydrate::page_step(&objects, &stale) else {
        panic!()
    };
    assert_eq!(again.pending.len(), 2);

    hashing.fail_current();
    assert!(hashing.done());
    assert!(matches!(
        dehydrate::page_step(&objects, &hashing.hashed),
        PageStep::Check(_)
    ));
}

/// A report written before the reasons were counted (no `unreadable_by_reason`) still parses,
/// with no reasons, and reads back byte for byte, so its digest (which the record binds) holds.
#[test]
fn data_dehydrate_old_report_without_reasons_parses() {
    let old = json!({
        "schema_version": 1, "instance": "tenant-a", "generation": "1796000000000",
        "frozen_since_ms": NOW - DAY, "requested_ms": 1_796_000_000_000u64, "finished_ms": NOW,
        "min_retention_days": 30,
        "bucket_checks": {"private": true, "governance": true, "key_rights": true,
            "lifecycle": true},
        "r2_objects": 109_277, "bytes": 234_000_000_000u64,
        "counts": {"ok": 109_271, "missing": 1, "mismatch": 0, "lock_short": 0,
            "unreadable": 5},
        "newest_uploaded_ms": NOW - 2 * DAY
    })
    .to_string();
    let report: Report = serde_json::from_str(&old).unwrap();
    assert_eq!(report.counts.unreadable, 5);
    assert_eq!(
        report.counts.unreadable_by_reason,
        UnreadableByReason::default()
    );
    let back = serde_json::to_string(&report).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&back).unwrap(),
        serde_json::from_str::<Value>(&old).unwrap()
    );
    assert!(!back.contains("unreadable_by_reason"));
    // Progress and page summaries of the same age parse too.
    let progress: Progress = serde_json::from_value(json!({
        "schema_version": 1, "generation": "1796000000000", "pages_done": 3,
        "totals": {"objects": 3, "bytes": 3, "lines": 3,
            "counts": {"ok": 3, "missing": 0, "mismatch": 0, "lock_short": 0, "unreadable": 0}},
        "bucket_checks": {"private": true, "governance": true, "key_rights": true,
            "lifecycle": true},
        "updated_ms": NOW
    }))
    .unwrap();
    assert_eq!(progress.totals.counts.ok, 3);
}
