//! A Data backup's owner-approved rescan, the named consumer stop, and `data_backup_status`'s
//! pure parts (docs/plans/backblaze-backup.md, "Rescan" and "Progress").

use pigeon_capabilities::data_backup::{self, Totals};
use pigeon_capabilities::instances::{
    data_plan::{self, QueueConsumer, SeenData},
    plan::{self, Ledger, Step},
    record::Instance,
};
use serde_json::json;

/// A Data store with a B2 backup and its Jobs audit bucket, in a dedicated linked account or,
/// `shared`, as a shared account tenant.
fn backed(id: &str, shared: bool) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": "00000000000000000000000000000001"},
        "shared_sites": shared,
        "data": {
            "placement": "own_worker",
            "backup": {"bucket": "example-backup-bucket",
                "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006"},
        },
        "jobs": {"audit_bucket": format!("{id}-jobs-audit")},
        "version": 1
    }))
    .unwrap()
}

/// What the account has once the backup was planned and applied: its queues, its own consumer,
/// the notification and the key.
fn ready(id: &str) -> SeenData {
    let data = format!("{id}-data");
    SeenData {
        bucket_exists: true,
        database: Some("db".into()),
        catalog: Some("catalog".into()),
        bound_catalog: Some("catalog".into()),
        worker_exists: true,
        artifact: Some("artifact".into()),
        queues: vec![format!("{data}-backup-dlq"), format!("{data}-backup")],
        backup_consumers: vec![QueueConsumer::worker(&data)],
        notification: true,
        backup_key: true,
        ..SeenData::default()
    }
}

/// The ledger after every change of `steps` was applied, in order.
fn applied(mut ledger: Ledger, steps: &[Step]) -> Ledger {
    for step in steps.iter().filter(|s| s.changes()) {
        plan::record(&mut ledger, step);
    }
    ledger
}

/// The ledger of a backup that was planned and applied once, before rescans existed.
fn deployed(record: &Instance, seen: &SeenData) -> Ledger {
    let data = format!("{}-data", record.id);
    let base = Ledger {
        buckets: vec![data.clone()],
        databases: vec![data.clone(), format!("{data}-catalog")],
        queues: vec![format!("{data}-backup-dlq"), format!("{data}-backup")],
        ..Ledger::default()
    };
    // The first plan uploaded the store's Worker, so pigeon holds it.
    let first = SeenData {
        worker_exists: false,
        ..seen.clone()
    };
    applied(
        base.clone(),
        &data_plan::data_steps(record, &first, &base, None),
    )
}

/// The first generation is the hash it always was: `inventory-v1`, the destination and the
/// audit bucket, nothing else.
fn first_generation(record: &Instance) -> String {
    pigeon_core::oauth::hash(
        &json!({
            "layout": "inventory-v1",
            "destination": pigeon_capabilities::data_store::backup(record).unwrap(),
            "audit": pigeon_capabilities::data_store::backup_audit_bucket(record),
        })
        .to_string(),
    )
}

fn position(steps: &[Step], wanted: impl Fn(&Step) -> bool) -> usize {
    steps
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("{steps:?}"))
}

/// Without the flag nothing changes: the generation is byte-identical, and an existing
/// backup's plan neither uploads its Worker nor queues an inventory, for a dedicated account
/// and for a shared account tenant.
#[test]
fn data_backup_without_rescan_keeps_its_generation_and_plan() {
    for shared in [false, true] {
        let record = backed("tenant-a", shared);
        let seen = ready("tenant-a");
        let generation = first_generation(&record);
        assert_eq!(
            data_plan::backup_generation(&record).as_deref(),
            Some(generation.as_str())
        );
        assert_eq!(
            data_plan::backup_generation_at(&record, 0).as_deref(),
            Some(generation.as_str())
        );

        // A first plan queues the first generation, with no rescan in any step.
        let fresh = Ledger {
            buckets: vec!["tenant-a-data".into()],
            databases: vec!["tenant-a-data".into(), "tenant-a-data-catalog".into()],
            queues: vec![
                "tenant-a-data-backup-dlq".into(),
                "tenant-a-data-backup".into(),
            ],
            ..Ledger::default()
        };
        let first = data_plan::data_steps(&record, &seen, &fresh, None);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&data_plan::data_steps_with(
                &record, &seen, &fresh, None, false
            ))
            .unwrap()
        );
        let text = serde_json::to_string(&first).unwrap();
        assert!(!text.contains("rescan"), "{text}");
        assert!(first.iter().any(|s| matches!(s,
            Step::QueueBackupInventory { generation: g, rescan: None, .. } if *g == generation)));
        assert!(
            plan::describe(&first)
                .iter()
                .any(|l| l.as_str().unwrap_or_default() == "scan existing Data objects in bounded pages and enqueue their B2 backups on tenant-a-data-backup")
        );

        // Once applied, the next plan does nothing to the backup; the ledger keeps no rescan.
        let ledger = deployed(&record, &seen);
        assert_eq!(
            ledger.backup_inventory.as_deref(),
            Some(generation.as_str())
        );
        assert_eq!(ledger.backup_rescans, 0);
        assert!(!serde_json::to_string(&ledger).unwrap().contains("rescan"));
        let again = data_plan::data_steps(&record, &seen, &ledger, None);
        assert!(!again.iter().any(Step::stops), "{again:?}");
        assert!(
            !again.iter().any(|s| matches!(
                s,
                Step::QueueBackupInventory { .. } | Step::UploadDataWorker { .. }
            )),
            "{again:?}"
        );
    }
}

/// With the flag: the Data Worker is uploaded again binding a new generation, its kickoff is
/// queued after that upload, and the ledger takes the new generation only with the kickoff.
#[test]
fn data_backup_rescan_uploads_the_worker_then_queues_a_new_generation() {
    for shared in [false, true] {
        let record = backed("tenant-a", shared);
        let seen = ready("tenant-a");
        let ledger = deployed(&record, &seen);
        let first = first_generation(&record);

        let steps = data_plan::data_steps_with(&record, &seen, &ledger, None, true);
        assert!(!steps.iter().any(Step::stops), "{steps:?}");
        let upload = position(&steps, |s| matches!(s, Step::UploadDataWorker { .. }));
        let kickoff = position(&steps, |s| matches!(s, Step::QueueBackupInventory { .. }));
        assert!(upload < kickoff, "{steps:?}");
        let Step::UploadDataWorker {
            backup_rescan,
            module,
            replaces,
            ..
        } = &steps[upload]
        else {
            unreachable!()
        };
        assert_eq!(*backup_rescan, Some(1));
        assert!(*replaces);
        assert_ne!(
            Some(module),
            ledger
                .workers
                .iter()
                .find(|(n, _)| n == "tenant-a-data")
                .map(|(_, d)| d)
        );
        let Step::QueueBackupInventory {
            generation, rescan, ..
        } = &steps[kickoff]
        else {
            unreachable!()
        };
        assert_eq!(*rescan, Some(1));
        assert_ne!(*generation, first);
        assert_eq!(
            data_plan::backup_generation_at(&record, 1).as_deref(),
            Some(generation.as_str())
        );

        // The upload binds exactly that generation for the Worker's check.
        let mut metadata = json!({ "bindings": [] });
        data_plan::bind_backup_inventory(&mut metadata, &record, Some(generation));
        assert!(
            metadata["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["name"] == "BACKUP_GENERATION" && b["text"] == generation.as_str())
        );

        if !shared {
            for line in plan::describe(&steps) {
                let line = line.as_str().unwrap_or_default().to_string();
                if line.contains("rescan") {
                    println!("rescan plan: {line}");
                }
            }
        }

        // The ledger moves only with the kickoff: after the upload alone (a failed apply), it
        // still holds the first generation, and a retry plans the same rescan again.
        let mut partial = ledger.clone();
        plan::record(&mut partial, &steps[upload]);
        assert_eq!(partial.backup_inventory.as_deref(), Some(first.as_str()));
        assert_eq!(partial.backup_rescans, 0);
        let retry = data_plan::data_steps_with(&record, &seen, &partial, None, true);
        assert!(retry.iter().any(|s| matches!(s,
            Step::QueueBackupInventory { generation: g, rescan: Some(1), .. } if g == generation)));
        let mut done = partial.clone();
        plan::record(&mut done, &steps[kickoff]);
        assert_eq!(done.backup_inventory.as_deref(), Some(generation.as_str()));
        assert_eq!(done.backup_rescans, 1);

        // Then, without the flag, the plan is at rest on the new generation; another rescan
        // is the next one.
        let done = applied(ledger.clone(), &steps);
        assert_eq!(done.backup_rescans, 1);
        let rest = data_plan::data_steps(&record, &seen, &done, None);
        assert!(
            !rest.iter().any(|s| matches!(
                s,
                Step::QueueBackupInventory { .. } | Step::UploadDataWorker { .. }
            )),
            "{rest:?}"
        );
        let next = data_plan::data_steps_with(&record, &seen, &done, None, true);
        assert!(next.iter().any(|s| matches!(
            s,
            Step::QueueBackupInventory {
                rescan: Some(2),
                ..
            }
        )));
    }
}

/// A shared account tenant's reviewed plan carries its own rescan, never another
/// generation.
#[test]
fn data_backup_rescan_of_a_shared_tenant_passes_review_only_with_its_own_generation() {
    use pigeon_capabilities::instances::tenancy::Group;

    let incumbent: Instance = serde_json::from_value(json!({
        "id": "incumbent-a", "title": "incumbent-a",
        "account": {"kind": "linked", "account_id": "00000000000000000000000000000001"},
        "zones": ["shared.example"],
        "repo": {"kind": "github", "full_name": "fixture/incumbent-a"},
        "site": {"publishing": {"state": "enabled", "site": "public"}},
        "worker": "incumbent-a",
        "sites": [{"name": "public", "bucket": "incumbent-a-site",
            "targets": [{"kind": "domain", "hostname": "incumbent-a.example.test"}]}],
        "version": 1
    }))
    .unwrap();
    let owned = Ledger {
        workers: vec![("incumbent-a".into(), "site".into())],
        buckets: vec!["incumbent-a-site".into()],
        domains: vec!["incumbent-a.example.test".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&incumbent, &owned, None).unwrap();
    group.admit("tenant-a", group.revision).unwrap();
    let record = backed("tenant-a", true);
    let queue = "tenant-a-data-backup";
    let step = |generation: Option<String>, rescan: Option<u32>| {
        serde_json::from_value::<Step>(json!({"step": "queue_backup_inventory", "queue": queue,
            "generation": generation, "rescan": rescan}))
        .unwrap()
    };
    let own = step(data_plan::backup_generation_at(&record, 1), Some(1));
    assert!(group.prepare(&record, &[own]).is_ok());
    for (generation, rescan) in [
        (data_plan::backup_generation_at(&record, 0), Some(1)),
        (data_plan::backup_generation_at(&record, 2), Some(1)),
        (data_plan::backup_generation_at(&record, 1), None),
    ] {
        assert!(
            group.prepare(&record, &[step(generation, rescan)]).is_err(),
            "{rescan:?}"
        );
    }
}

/// The flag is refused, each with its reason: no backup, no key, another consumer.
#[test]
fn data_backup_rescan_is_refused_without_a_backup_its_key_or_its_own_consumer() {
    let stop = |record: &Instance, seen: &SeenData| -> String {
        let steps = data_plan::data_steps_with(record, seen, &Ledger::default(), None, true);
        match steps.as_slice() {
            [Step::Blocked { why }] => why.clone(),
            other => panic!("{other:?}"),
        }
    };
    for shared in [false, true] {
        let record = backed("tenant-a", shared);
        let mut plain = serde_json::to_value(&record).unwrap();
        plain["data"].as_object_mut().unwrap().remove("backup");
        let plain: Instance = serde_json::from_value(plain).unwrap();
        let why = stop(&plain, &ready("tenant-a"));
        assert!(why.contains("names none (data.backup)"), "{why}");

        let keyless = SeenData {
            backup_key: false,
            ..ready("tenant-a")
        };
        let why = stop(&record, &keyless);
        assert!(
            why.contains("needs the B2 key") && why.contains("DATA_B2_TENANT_A_DATA"),
            "{why}"
        );

        let taken = SeenData {
            backup_consumers: vec![
                QueueConsumer::worker("tenant-a-old"),
                QueueConsumer::http_pull(),
            ],
            ..ready("tenant-a")
        };
        let why = stop(&record, &taken);
        assert!(
            why.contains(
                "read by Worker tenant-a-old and an HTTP pull consumer, not tenant-a-data"
            ),
            "{why}"
        );
        if !shared {
            println!(
                "rescan refused (no backup): stop: {}",
                stop(&plain, &ready("tenant-a"))
            );
            println!("rescan refused (no key): stop: {}", stop(&record, &keyless));
            println!("rescan refused (consumer): stop: {why}");
        }

        let unconfigured = SeenData {
            backup_consumers: Vec::new(),
            ..ready("tenant-a")
        };
        assert!(stop(&record, &unconfigured).contains("plan once without the rescan"));
    }
}

/// The stop for a conflicting consumer names each one, by the provider's own answer, and where
/// to remove it; pigeon removes none.
#[test]
fn data_backup_queue_conflict_names_worker_and_http_pull_consumers() {
    let answer = json!([
        {"type": "worker", "script_name": "tenant-a-old", "queue_name": "tenant-a-data-backup"},
        {"type": "http_pull", "queue_name": "tenant-a-data-backup"},
    ]);
    let consumers = data_plan::queue_consumers(&answer);
    assert_eq!(
        consumers,
        [
            QueueConsumer::worker("tenant-a-old"),
            QueueConsumer::http_pull()
        ]
    );
    // The older field name still reads as a Worker.
    assert_eq!(
        data_plan::queue_consumers(&json!([{"script": "tenant-a-data"}])),
        [QueueConsumer::worker("tenant-a-data")]
    );
    for shared in [false, true] {
        let record = backed("tenant-a", shared);
        let seen = SeenData {
            backup_consumers: consumers.clone(),
            ..ready("tenant-a")
        };
        let steps =
            data_plan::data_steps(&record, &seen, &deployed(&record, &ready("tenant-a")), None);
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, Step::ConfigureBackupConsumer { .. }))
        );
        let lines: Vec<String> = plan::describe(&steps)
            .iter()
            .filter_map(|l| l.as_str().map(str::to_string))
            .filter(|l| l.starts_with("stop: backup queue"))
            .collect();
        assert_eq!(
            lines,
            [
                "stop: backup queue tenant-a-data-backup: read by Worker tenant-a-old and an HTTP \
              pull consumer, not tenant-a-data: remove them in the provider dashboard (Queues → \
              tenant-a-data-backup → Consumers), then plan again; pigeon leaves it alone"
            ]
        );
        if !shared {
            println!("named consumer stop: {}", lines[0]);
        }
    }
    // One other consumer, with the store's own Worker beside it.
    let one = data_plan::consumer_conflict(
        "tenant-a-data-backup",
        "tenant-a-data",
        &[
            QueueConsumer::worker("tenant-a-data"),
            QueueConsumer::worker("tenant-a-old"),
        ],
    );
    assert!(
        one.starts_with("read by Worker tenant-a-old, not tenant-a-data: remove it"),
        "{one}"
    );
}

/// A receipt as the Data Worker writes it (`pigeon_ingest::audit::terminal_object`).
fn receipt(
    instance: &str,
    run: &str,
    stored: u64,
    duplicates: u64,
    failed: u64,
    bytes: u64,
    finished_ms: u64,
) -> Vec<u8> {
    use pigeon_ingest::audit::{PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal};
    let terminal = PipelineTerminal {
        run_id: run.into(),
        started_ms: 1,
        finished_ms,
        outcome: if failed > 0 {
            PipelineOutcome::Failed
        } else {
            PipelineOutcome::Succeeded
        },
        cleanup: None,
        counts: PipelineCounts {
            examined: 1,
            stored,
            duplicates,
            failed,
            bytes_read: if stored + duplicates > 0 { bytes } else { 0 },
            bytes_written: if stored > 0 { bytes } else { 0 },
            ..Default::default()
        },
        estimated_usd_micros: None,
        reason: None,
    };
    let object =
        pigeon_ingest::audit::terminal_object(instance, PipelineKind::BackblazeBackup, &terminal)
            .unwrap();
    assert!(
        object
            .key
            .starts_with(&data_backup::receipts_prefix(instance))
    );
    object.json
}

/// `data_backup_status` totals the receipts by outcome with their bytes, says when the totals
/// are one page of several, and names no object.
#[test]
fn data_backup_status_totals_receipts_and_says_when_partial() {
    let mut totals = Totals::default();
    for body in [
        receipt("tenant-a", "a1", 1, 0, 0, 100, 10),
        receipt("tenant-a", "a2", 1, 0, 0, 50, 30),
        receipt("tenant-a", "a3", 0, 1, 0, 70, 20),
        receipt("tenant-a", "a4", 0, 0, 1, 0, 25),
        receipt("tenant-a", "a5", 0, 0, 0, 0, 5),
        receipt("tenant-b", "b1", 1, 0, 0, 999, 99),
        b"not json".to_vec(),
    ] {
        totals.add("tenant-a", &body);
    }
    assert_eq!(
        (
            totals.scanned,
            totals.copied,
            totals.duplicate,
            totals.failed,
            totals.missing,
            totals.unreadable
        ),
        (7, 2, 1, 1, 1, 2)
    );
    assert_eq!(
        (
            totals.bytes.copied,
            totals.bytes.duplicate,
            totals.bytes.failed
        ),
        (150, 70, 0)
    );
    assert_eq!(totals.last_receipt_ms, Some(30));

    let whole = data_backup::receipts(&totals, None, false);
    assert_eq!(whole["partial"], false);
    assert_eq!(whole["next_cursor"], json!(null));
    let first = data_backup::receipts(&totals, Some("next-page".into()), false);
    assert_eq!(first["partial"], true);
    assert_eq!(first["next_cursor"], "next-page");
    assert_eq!(data_backup::receipts(&totals, None, true)["partial"], true);
    println!("data_backup_status receipts: {first}");

    // No object is named: the receipts and the answer hold counts, bytes and times only.
    let text = first.to_string();
    for field in ["key", "blobs/", "sha256"] {
        assert!(!text.contains(field), "{text}");
    }
    assert_eq!(
        data_backup::receipts_prefix("space/tenant-a"),
        "audit/v1/instances/space%2Ftenant-a/jobs/backblaze-backup/"
    );
}

/// The inventory's state from the ledger and the Data Worker's progress object, the queues'
/// backlog from the provider's answer, and the consumers with any conflict.
#[test]
fn data_backup_status_reads_inventory_backlog_and_consumers() {
    use pigeon_ingest::backup_inventory::{Progress, progress_key};

    let record = backed("tenant-a", true);
    let ledger = deployed(&record, &ready("tenant-a"));
    let current = data_plan::backup_generation(&record).unwrap();
    let progress =
        |has_next| serde_json::to_vec(&Progress::after_page(&current, has_next, 42)).unwrap();
    let state = |body: Option<&[u8]>, ledger: &Ledger| {
        data_backup::inventory(&record, ledger, body)["state"].clone()
    };
    assert_eq!(state(Some(&progress(true)), &ledger), "in_progress");
    assert_eq!(state(Some(&progress(false)), &ledger), "finished");
    assert_eq!(state(None, &ledger), "unknown");
    assert_eq!(
        state(Some(&progress(false)), &Ledger::default()),
        "not_queued"
    );
    let inventory = data_backup::inventory(&record, &ledger, Some(&progress(true)));
    assert_eq!(inventory["current_generation"], current.as_str());
    assert_eq!(inventory["last_queued_generation"], current.as_str());
    assert_eq!(inventory["rescans"], 0);
    assert_eq!(inventory["updated_ms"], 42);
    // A stale generation's progress says nothing about the current one.
    let rescanned = Ledger {
        backup_rescans: 1,
        backup_inventory: data_plan::backup_generation_at(&record, 1),
        ..ledger.clone()
    };
    assert_eq!(state(Some(&progress(false)), &rescanned), "unknown");
    assert_eq!(
        progress_key("tenant-a", &current),
        format!("audit/v1/instances/tenant-a/backup-inventory/{current}.json")
    );

    let answer = json!({"data": {"viewer": {"accounts": [{
        "backup": [{"avg": {"messages": 12.4, "bytes": 2048.0}}],
        "dlq": [],
    }]}}});
    assert_eq!(
        data_backup::backlog_of(&answer, "backup"),
        json!({"messages": 12, "bytes": 2048})
    );
    assert_eq!(
        data_backup::backlog_of(&answer, "dlq"),
        json!({"messages": 0, "bytes": 0})
    );
    let query = data_backup::backlog_query("00000000000000000000000000000001", "q1", "q2", "t");
    assert!(
        query["query"]
            .as_str()
            .unwrap()
            .contains("queueBacklogAdaptiveGroups")
    );

    let own = data_backup::consumers(&record, &[QueueConsumer::worker("tenant-a-data")]);
    assert_eq!(own["conflict"], json!(null));
    let taken = data_backup::consumers(
        &record,
        &[
            QueueConsumer::worker("tenant-a-old"),
            QueueConsumer::http_pull(),
        ],
    );
    assert_eq!(
        taken["consumers"],
        json!([{"kind": "worker", "script": "tenant-a-old"}, {"kind": "http_pull"}])
    );
    assert!(
        taken["conflict"]
            .as_str()
            .unwrap()
            .contains("an HTTP pull consumer")
    );
}

/// Every B2 backup upload with a body carries a signed `content-md5` of exactly that body: the
/// bucket's default Object Lock retention refuses a PutObject or UploadPart without an
/// integrity header. The metadata names and values are those the backup always sent.
#[test]
fn data_backup_uploads_carry_a_signed_content_md5() {
    use pigeon_core::s3;
    use pigeon_ingest::backup_upload::{content_md5, metadata, part_headers, put_headers};
    use pigeon_ingest::datastore::sha256_hex;

    assert_eq!(content_md5(b""), "1B2M2Y8AsgTpgAmY7PhCfg==");
    assert_eq!(
        content_md5(b"portable manifest"),
        "osbdHzR6NMkXHJQYVXbv/g=="
    );

    // The single PUT: the four metadata headers, unchanged, and the body's MD5.
    let body = b"portable manifest";
    let source = "runs/東京/checkpoint.json";
    let sha = sha256_hex(body);
    let headers = put_headers(source, &sha, body);
    assert_eq!(&headers[..4], metadata(source, &sha).as_slice());
    let names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "x-amz-meta-sha256",
            "x-amz-meta-pigeon-r2-key",
            "x-amz-acl",
            "x-amz-server-side-encryption",
            "content-md5"
        ]
    );
    assert_eq!(
        headers[1].1,
        pigeon_core::webauthn::b64url(source.as_bytes())
    );
    assert_eq!(headers[4].1, "osbdHzR6NMkXHJQYVXbv/g==");

    let endpoint = s3::Endpoint {
        base: "https://s3.ca-east-006.backblazeb2.com".into(),
        region: "ca-east-006".into(),
    };
    let keys = s3::Keys {
        access_key_id: "0000000000000000000000001".into(),
        secret_access_key: "not-a-secret".into(),
    };
    let signed = s3::sign(
        "PUT",
        &endpoint,
        &s3::object_path("example-backup-bucket", "backup/v1/object"),
        &[],
        &headers,
        &sha,
        &keys,
        "20261204T000000Z",
    );
    let header = |name: &str| {
        signed
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    assert_eq!(header("content-md5"), "osbdHzR6NMkXHJQYVXbv/g==");
    let signed_headers = header("authorization")
        .split("SignedHeaders=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .to_string();
    assert!(
        signed_headers.split(';').any(|h| h == "content-md5"),
        "{signed_headers}"
    );
    // The MD5 is part of the signature: another body's MD5 signs differently.
    let mut other = headers.clone();
    other[4].1 = content_md5(b"another body");
    let resigned = s3::sign(
        "PUT",
        &endpoint,
        &s3::object_path("example-backup-bucket", "backup/v1/object"),
        &[],
        &other,
        &sha,
        &keys,
        "20261204T000000Z",
    );
    assert_ne!(
        resigned.iter().find(|(k, _)| k == "authorization"),
        signed.iter().find(|(k, _)| k == "authorization")
    );

    // Each UploadPart carries the MD5 of its own part.
    let object: Vec<u8> = (0..40_000u32).map(|i| (i * 31 % 251) as u8).collect();
    for part in object.chunks(16_384) {
        let headers = part_headers(part);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "content-md5");
        assert_eq!(headers[0].1, content_md5(part));
        assert_ne!(headers[0].1, content_md5(&object));
    }
}

/// A refused copy leaves a short reason in its receipt: a fixed category, the HTTP status and
/// B2's error `<Code>`, never its `<Message>`, an object key or a bucket name. A receipt
/// written before reasons still parses.
#[test]
fn data_backup_receipt_says_why_a_copy_failed() {
    use pigeon_ingest::audit::{
        FailureCategory, FailureReason, PipelineCounts, PipelineKind, PipelineOutcome,
        PipelineTerminal, terminal_object,
    };
    use pigeon_ingest::backup_upload::{b2_failure, error_code};

    let refused = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidRequest</Code><Message>Missing required header for this request: Content-MD5 on example-backup-bucket/backup/v1/blobs/sha256/abc</Message></Error>";
    let reason = b2_failure(400, refused);
    assert_eq!(
        reason,
        FailureReason {
            category: FailureCategory::B2Refused,
            status: Some(400),
            code: Some("InvalidRequest".into()),
        }
    );
    let terminal = PipelineTerminal {
        run_id: "a1".into(),
        started_ms: 1,
        finished_ms: 2,
        outcome: PipelineOutcome::Failed,
        cleanup: None,
        counts: PipelineCounts {
            examined: 1,
            failed: 1,
            ..Default::default()
        },
        estimated_usd_micros: None,
        reason: Some(reason),
    };
    let object = terminal_object("tenant-a", PipelineKind::BackblazeBackup, &terminal).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&object.json).unwrap();
    assert_eq!(
        record["job"]["reason"],
        json!({"category": "b2_refused", "status": 400, "code": "InvalidRequest"})
    );
    let text = String::from_utf8(object.json.clone()).unwrap();
    for named in [
        "example-backup-bucket",
        "backup/v1",
        "blobs/",
        "Missing",
        "Content-MD5",
    ] {
        assert!(!text.contains(named), "{text}");
    }

    // Unavailable for 5xx and 429; a code that is not a plain token, or a missing one, is
    // dropped; a long one is cut to 64 characters.
    assert_eq!(
        b2_failure(503, "<Error><Code>ServiceUnavailable</Code></Error>").category,
        FailureCategory::B2Unavailable
    );
    assert_eq!(b2_failure(429, "").category, FailureCategory::B2Unavailable);
    assert_eq!(b2_failure(403, "").code, None);
    assert_eq!(error_code("<Code>a/b key</Code>"), None);
    assert_eq!(
        error_code(&format!("<Code>{}</Code>", "A".repeat(100))).map(|c| c.len()),
        Some(64)
    );
    // A receipt with an unfit code is refused rather than written.
    let mut unfit = terminal.clone();
    unfit.reason = Some(FailureReason {
        category: FailureCategory::B2Refused,
        status: Some(400),
        code: Some("example-backup-bucket/object key".into()),
    });
    assert!(terminal_object("tenant-a", PipelineKind::BackblazeBackup, &unfit).is_none());

    // Old receipts have no reason, and still read.
    let old = json!({"run_id": "a0", "started_ms": 1, "finished_ms": 2, "outcome": "failed",
        "cleanup": null, "counts": {"examined": 1, "stored": 0, "duplicates": 0, "failed": 1,
        "bytes_read": 0, "bytes_written": 0}, "estimated_usd_micros": null});
    let old: PipelineTerminal = serde_json::from_value(old).unwrap();
    assert!(old.reason.is_none());
}

/// A failed receipt with a reason as the Data Worker writes it.
fn failed_receipt(instance: &str, run: &str, reason: serde_json::Value) -> Vec<u8> {
    let mut record: serde_json::Value =
        serde_json::from_slice(&receipt(instance, run, 0, 0, 1, 0, 40)).unwrap();
    record["job"]["reason"] = reason;
    serde_json::to_vec(&record).unwrap()
}

/// `data_backup_status` groups the failed receipts by reason, keeps the totals, and counts a
/// failed receipt from before reasons as failed under `unknown`.
#[test]
fn data_backup_status_groups_failures_by_reason() {
    let refused = json!({"category": "b2_refused", "status": 400, "code": "InvalidRequest"});
    let mut totals = Totals::default();
    for body in [
        receipt("tenant-a", "a1", 1, 0, 0, 100, 10),
        failed_receipt("tenant-a", "a2", refused.clone()),
        failed_receipt("tenant-a", "a3", refused.clone()),
        failed_receipt("tenant-a", "a4", refused),
        failed_receipt(
            "tenant-a",
            "a5",
            json!({"category": "config", "status": 401}),
        ),
        failed_receipt("tenant-a", "a6", json!({"category": "source_changed"})),
        receipt("tenant-a", "a7", 0, 0, 1, 0, 25),
        failed_receipt("tenant-a", "a8", json!({"category": "from_a_newer_writer"})),
    ] {
        totals.add("tenant-a", &body);
    }
    assert_eq!((totals.scanned, totals.copied, totals.failed), (8, 1, 7));
    let answer = data_backup::receipts(&totals, None, false);
    assert_eq!(answer["failed"], 7);
    assert_eq!(
        answer["failures_by_reason"],
        json!([
            {"category": "b2_refused", "status": 400, "code": "InvalidRequest", "count": 3},
            {"category": "config", "status": 401, "code": null, "count": 1},
            {"category": "other", "status": null, "code": null, "count": 1},
            {"category": "source_changed", "status": null, "code": null, "count": 1},
            {"category": "unknown", "status": null, "code": null, "count": 1},
        ])
    );
    println!("data_backup_status failures_by_reason: {answer}");

    // The groups are bounded: beyond the limit, failures count under `other`.
    let mut many = Totals::default();
    for i in 0..100 {
        many.add(
            "tenant-a",
            &failed_receipt(
                "tenant-a",
                &format!("m{i}"),
                json!({"category": "b2_refused", "status": 400, "code": format!("Code{i}")}),
            ),
        );
    }
    assert_eq!(many.failed, 100);
    assert_eq!(
        many.failures_by_reason.len(),
        data_backup::FAILURE_GROUPS_MAX
    );
    assert_eq!(
        many.failures_by_reason.iter().map(|g| g.count).sum::<u64>(),
        100
    );
}

/// One verification of the B2 destination per queue batch: a batch of N copies authorizes
/// once, and a refused check fails every message of the batch with a `config` reason.
#[test]
fn data_backup_verifies_the_destination_once_per_batch() {
    use pigeon_ingest::audit::{FailureCategory, FailureReason};
    use pigeon_ingest::backup_upload::Verified;
    use std::cell::Cell;

    let authorized = Cell::new(0);
    let mut batch = Verified::<&str>::default();
    for _ in 0..25 {
        let target = super::core::token_block_on(batch.get(|| async {
            authorized.set(authorized.get() + 1);
            Ok("example-backup-bucket")
        }));
        assert_eq!(target, Ok(&"example-backup-bucket"));
    }
    assert_eq!(authorized.get(), 1);

    let checked = Cell::new(0);
    let mut refused = Verified::<&str>::default();
    for _ in 0..25 {
        let failure = super::core::token_block_on(refused.get(|| async {
            checked.set(checked.get() + 1);
            Err(FailureReason {
                category: FailureCategory::B2Refused,
                status: Some(401),
                code: Some("unauthorized".into()),
            })
        }))
        .unwrap_err();
        assert_eq!(
            failure,
            FailureReason {
                category: FailureCategory::Config,
                status: Some(401),
                code: Some("unauthorized".into()),
            }
        );
    }
    assert_eq!(checked.get(), 1);
}
