//! A Data store's own name (docs/plans/linked-data.md, "The store's name"): a record's
//! `data.store` with `data.store_override` names the store's Worker, bucket and D1 database, and
//! everything named from them: its catalog, backup queues, ingest Container app, B2 key slot,
//! publisher slots and default audit bucket. Without the override every name is as before.
//! Placeholders only.

use pigeon_capabilities::data_store;
use pigeon_capabilities::instances::{
    data_ingest_runtime, data_plan, data_publisher,
    plan::{Ledger, Step},
    record::{self, Instance, Rules},
    tenancy::{self, Claim, Group, Kind, Proof, Resource},
};
use serde_json::{Value, json};

const ACCOUNT: &str = "00000000000000000000000000000001";
const OTHER_ACCOUNT: &str = "00000000000000000000000000000002";
const STORE: &str = "space-tenant-a-data";
const DERIVED: &str = "tenant-a-data";

fn rules() -> Rules<'static> {
    Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    }
}

fn instance(value: Value) -> Instance {
    serde_json::from_value(value).unwrap()
}

/// The Backblaze runner, pinned by digest in `account`'s registry.
fn runtime(account: &str) -> Value {
    json!({"image": format!(
        "registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:{}", "e".repeat(64)),
        "revision": "c".repeat(40)})
}

/// Shared tenant `tenant-a` with its site Worker `space-tenant-a` and a Data store in its own
/// Worker with every part named from the store: a minted publisher, a B2 backup, a Backblaze
/// connection run in its Container, and Jobs. `store`, when given, is its own name, with the
/// override; the Jobs audit bucket is then `{store}-audit`, else `tenant-a-jobs-audit`.
fn tenant_value(store: Option<&str>) -> Value {
    let mut data = json!({
        "placement": "own_worker",
        "multipart_mint": true,
        "backup": {"bucket": "example-backup-bucket",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006"},
        "ingest": {
            "connections": {"b2-example": {
                "provider": "backblaze", "name": "b2-example", "region": "ca-east-006",
                "bucket": "example-source-bucket", "runtime": runtime(ACCOUNT)}},
            "source_generations": {"b2-example": "g".repeat(43)},
        },
    });
    let audit = match store {
        Some(store) => {
            data["store"] = json!(store);
            data["store_override"] = json!(true);
            format!("{store}-audit")
        }
        None => "tenant-a-jobs-audit".into(),
    };
    json!({
        "id": "tenant-a",
        "title": "tenant-a",
        "account": {"kind": "linked", "account_id": ACCOUNT},
        "shared_sites": true,
        "zones": ["example.test"],
        "repo": {"kind": "github", "full_name": "fixture/tenant-a"},
        "site": {"publishing": {"state": "enabled", "site": "public"}},
        "worker": "space-tenant-a",
        "worker_override": true,
        "sites": [{"name": "public", "bucket": "space-tenant-a-site",
            "targets": [{"kind": "domain", "hostname": "tenant-a.example.test"}]}],
        "data": data,
        "jobs": {"audit_bucket": audit},
        "version": 1
    })
}

fn overridden() -> Instance {
    instance(tenant_value(Some(STORE)))
}

fn derived() -> Instance {
    instance(tenant_value(None))
}

/// Every string in `value`, keys included.
fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                strings(v, out);
            }
        }
        _ => {}
    }
}

/// Strings of `value` naming the derived store, `tenant-a-data` or `TENANT_A_DATA`, other than
/// as part of the store's own name.
fn derived_mentions(value: &Value) -> Vec<String> {
    let mut all = Vec::new();
    strings(value, &mut all);
    all.into_iter()
        .filter(|s| {
            let rest = s
                .replace("space-tenant-a-data", "")
                .replace("SPACE_TENANT_A_DATA", "");
            rest.contains("tenant-a-data") || rest.contains("TENANT_A_DATA")
        })
        .collect()
}

fn step(value: Value) -> Step {
    serde_json::from_value(value).unwrap()
}

/// The steps of a first plan for `record` in an empty account, with a Data Worker build.
fn first_plan(record: &Instance) -> Vec<Step> {
    let seen = data_plan::SeenData {
        artifact: Some("artifact".into()),
        backup_key: true,
        source_slots: pigeon_capabilities::ingest::connections::owned_bindings(record)
            .unwrap()
            .into_iter()
            .map(|b| b.slot)
            .collect(),
        ..data_plan::SeenData::default()
    };
    data_plan::data_steps(record, &seen, &Ledger::default(), None)
}

/// The names every planned step writes or binds, by the step's own field names.
fn step_names(steps: &[Step]) -> Vec<String> {
    let mut out = Vec::new();
    for s in steps {
        let v = serde_json::to_value(s).unwrap();
        for field in [
            "name",
            "bucket",
            "database",
            "catalog",
            "queue",
            "worker",
            "dead_letter",
            "consumer",
        ] {
            if let Some(name) = v[field].as_str() {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn admitted() -> Group {
    let mut group = Group::new(ACCOUNT.into());
    group.admit("tenant-a", group.revision).unwrap();
    group
}

/// A shared tenant's Data export (docs/plans/data-export.md): its record claims the export key's
/// own slot, beside the backup's, its plan binds the export on its own Data Worker, and its
/// reviewed proof permits every step; with or without the store's own name.
#[test]
fn a_tenant_export_claims_and_binds_its_own_key_slot() {
    for (store, slot, backup_slot) in [
        (None, "DATA_B2X_TENANT_A_DATA", "DATA_B2_TENANT_A_DATA"),
        (
            Some(STORE),
            "SPACE_TENANT_A_DATA_B2_EXPORT_KEY",
            "SPACE_TENANT_A_DATA_B2_KEY",
        ),
    ] {
        let mut value = tenant_value(store);
        value["data"]["export"] = json!({"bucket": "example-export-bucket",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006",
            "mode": "dry_run"});
        let record = instance(value);
        assert_eq!(tenancy::profile_problem(&record), None);
        assert_eq!(
            record::validate(&record, &[], &rules()),
            Vec::<String>::new()
        );
        assert_eq!(data_store::export_slot(&record), slot);
        assert_eq!(tenancy::tenant_export_slot(&record).as_deref(), Some(slot));
        let claimed: Vec<(Kind, String)> = tenancy::resources(&record)
            .into_iter()
            .map(|r| (r.kind, r.id))
            .collect();
        for wanted in [slot, backup_slot] {
            assert!(
                claimed.contains(&(Kind::Secret, wanted.into())),
                "{wanted} in {claimed:?}"
            );
        }

        let steps = first_plan(&record);
        assert!(steps.iter().all(|s| !s.stops()), "{steps:#?}");
        assert!(
            steps.iter().any(|s| matches!(s,
                Step::UploadDataWorker { export: Some(e), .. }
                if e.bucket == "example-export-bucket")),
            "{steps:#?}"
        );
        let proof = admitted().prepare(&record, &steps).unwrap();
        for s in steps.iter().filter(|s| !matches!(s, Step::Ok { .. })) {
            assert_eq!(tenancy::permit_step(&proof, s), Ok(()), "{s:?}");
        }
        // Another store's export slot is never this one's.
        assert_ne!(slot, data_store::b2_slot_for("export-tenant-a-data", false));
    }
}

/// A shared tenant's export without a backup: it still claims its export slot and its backup
/// queues (the export runs on them), claims no backup slot, and its proof permits every step.
#[test]
fn a_tenant_export_without_a_backup_claims_its_queues() {
    let mut value = tenant_value(None);
    let data = value["data"].as_object_mut().unwrap();
    data.remove("backup");
    data.insert(
        "export".into(),
        json!({"bucket": "example-export-bucket",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006",
            "mode": "dry_run"}),
    );
    let record = instance(value);
    assert_eq!(tenancy::profile_problem(&record), None);
    assert_eq!(
        record::validate(&record, &[], &rules()),
        Vec::<String>::new()
    );
    assert_eq!(
        tenancy::tenant_export_slot(&record).as_deref(),
        Some("DATA_B2X_TENANT_A_DATA")
    );
    assert_eq!(tenancy::tenant_backup_slot(&record), None);
    assert_eq!(
        tenancy::tenant_backup_queues(&record),
        ["tenant-a-data-backup", "tenant-a-data-backup-dlq"]
    );
    let steps = first_plan(&record);
    assert!(steps.iter().all(|s| !s.stops()), "{steps:#?}");
    assert!(
        steps.iter().any(|s| matches!(
            s,
            Step::UploadDataWorker {
                backup: None,
                export: Some(_),
                ..
            }
        )),
        "{steps:#?}"
    );
    let proof = admitted().prepare(&record, &steps).unwrap();
    for s in steps.iter().filter(|s| s.changes()) {
        assert_eq!(tenancy::permit_step(&proof, s), Ok(()), "{s:?}");
    }
}

/// With `data.store` and the override, the store, its catalog, queues, Container app, B2 key
/// slot, publisher slots and default audit bucket are all named from `space-tenant-a-data`; the
/// reviewed proof carries the name, `permit_step` allows exactly those names and refuses the
/// derived `tenant-a-data` ones, and nothing the plan, the claims or the proof hold names the
/// derived store.
#[test]
fn an_overridden_store_names_everything_from_its_own_name() {
    use pigeon_capabilities::ingest::connections;
    let record = overridden();
    assert_eq!(tenancy::profile_problem(&record), None);
    assert_eq!(
        record::validate(&record, &[], &rules()),
        Vec::<String>::new()
    );

    // The names, each from the one source.
    assert_eq!(data_store::store_name(&record), STORE);
    assert_eq!(data_store::derived_store_name(&record), DERIVED);
    assert_eq!(data_store::store_override(&record), Some(STORE));
    assert!(data_store::overridden(&record));
    assert_eq!(data_store::b2_slot(&record), "SPACE_TENANT_A_DATA_B2_KEY");
    assert_eq!(
        data_store::b2_slot_for(STORE, true),
        "SPACE_TENANT_A_DATA_B2_KEY"
    );
    assert_eq!(
        tenancy::tenant_backup_slot(&record).as_deref(),
        Some("SPACE_TENANT_A_DATA_B2_KEY")
    );
    assert_eq!(
        tenancy::tenant_backup_queues(&record),
        [
            "space-tenant-a-data-backup",
            "space-tenant-a-data-backup-dlq"
        ]
    );
    let app = data_ingest_runtime::application_name(STORE);
    assert_eq!(tenancy::container_app(&record), Some(app.clone()));
    let prefix = data_publisher::slot_prefix(&record);
    assert_eq!(prefix, "SPACE_TENANT_A_DATA_PUBLISH_");
    let fingerprint = "c".repeat(64);
    let slot = data_publisher::slot(&record, &fingerprint);
    assert_eq!(
        slot,
        format!("SPACE_TENANT_A_DATA_PUBLISH_{}", "c".repeat(24))
    );
    assert_eq!(
        pigeon_capabilities::jobs_audit::record_default_bucket(&record),
        "space-tenant-a-data-audit"
    );
    // The audit bucket ingest brings, when Jobs names none.
    let mut no_jobs = tenant_value(Some(STORE));
    no_jobs.as_object_mut().unwrap().remove("jobs");
    assert_eq!(
        pigeon_capabilities::jobs_audit::planned_bucket(&instance(no_jobs)).as_deref(),
        Some("space-tenant-a-data-audit")
    );

    // The claims: exactly the store's names, its site's and its slots.
    let sources: Vec<String> = connections::owned_bindings(&record)
        .unwrap()
        .into_iter()
        .map(|b| b.slot)
        .collect();
    assert_eq!(sources.len(), 1);
    let mut expected: Vec<(Kind, String)> = vec![
        (Kind::Worker, "space-tenant-a".into()),
        (Kind::Bucket, "space-tenant-a-site".into()),
        (Kind::Domain, "tenant-a.example.test".into()),
        (Kind::Worker, STORE.into()),
        (Kind::Bucket, STORE.into()),
        (Kind::Database, STORE.into()),
        (Kind::Database, "space-tenant-a-data-catalog".into()),
        (Kind::Queue, "space-tenant-a-data-backup".into()),
        (Kind::Queue, "space-tenant-a-data-backup-dlq".into()),
        (Kind::Bucket, "space-tenant-a-data-audit".into()),
        (Kind::ContainerApp, app.clone()),
        (Kind::SecretPrefix, prefix.clone()),
        (Kind::Secret, "SPACE_TENANT_A_DATA_B2_KEY".into()),
        (Kind::Secret, sources[0].clone()),
        (Kind::SecretsStore, tenancy::STORE.into()),
    ];
    expected.sort();
    let mut claimed: Vec<(Kind, String)> = tenancy::resources(&record)
        .into_iter()
        .map(|r| (r.kind, r.id))
        .collect();
    claimed.sort();
    assert_eq!(claimed, expected);

    // The data plan writes and binds only the store's own names.
    let steps = first_plan(&record);
    assert!(steps.iter().all(|s| !s.stops()), "{steps:#?}");
    let names = step_names(&steps);
    for name in [
        STORE,
        "space-tenant-a-data-catalog",
        "space-tenant-a-data-backup",
        "space-tenant-a-data-backup-dlq",
    ] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    assert!(
        steps.iter().any(|s| matches!(s,
            Step::UploadDataWorker { name, bucket, database, catalog, .. }
            if name == STORE && bucket == STORE && database == STORE
                && catalog.as_deref() == Some("space-tenant-a-data-catalog"))),
        "{steps:#?}"
    );

    // The reviewed proof names the store; every step of the plan passes.
    let group = admitted();
    let proof = group.prepare(&record, &steps).unwrap();
    assert_eq!(proof.data_store.as_deref(), Some(STORE));
    for s in steps.iter().filter(|s| !matches!(s, Step::Ok { .. })) {
        assert_eq!(tenancy::permit_step(&proof, s), Ok(()), "{s:?}");
    }
    // A Data export the record does not name, its key slot unclaimed, is refused
    // (docs/plans/data-export.md): the same upload binding one.
    let mut exporting = steps
        .iter()
        .find(|s| matches!(s, Step::UploadDataWorker { .. }))
        .cloned()
        .unwrap();
    if let Step::UploadDataWorker { export, .. } = &mut exporting {
        *export = Some(Box::new(pigeon_ingest::export::Binding::new(
            "example-export-bucket",
            "https://s3.ca-east-006.backblazeb2.com",
            "ca-east-006",
            pigeon_ingest::export::Mode::DryRun,
            0,
        )));
    }
    assert!(tenancy::permit_step(&proof, &exporting).is_err());

    // Nothing anywhere names the derived store.
    for (what, value) in [
        ("plan", serde_json::to_value(&steps).unwrap()),
        (
            "resources",
            serde_json::to_value(tenancy::resources(&record)).unwrap(),
        ),
        ("proof", serde_json::to_value(&proof).unwrap()),
    ] {
        assert_eq!(derived_mentions(&value), Vec::<String>::new(), "{what}");
    }

    // The derived names, or the derived key slot, are refused.
    let upload = |name: &str, bucket: &str, database: &str| {
        step(
            json!({"step": "upload_data_worker", "name": name, "artifact": "a",
            "bucket": bucket, "database": database, "module": "m", "replaces": false}),
        )
    };
    for refused in [
        step(json!({"step": "create_bucket", "name": DERIVED, "jurisdiction": null})),
        step(json!({"step": "create_database", "name": DERIVED})),
        step(json!({"step": "create_database", "name": "tenant-a-data-catalog"})),
        step(json!({"step": "migrate", "database": DERIVED, "migrations": ["0001"]})),
        step(json!({"step": "enable_workers_dev", "name": DERIVED})),
        upload(DERIVED, DERIVED, DERIVED),
        upload(STORE, DERIVED, STORE),
        upload(STORE, STORE, DERIVED),
        step(json!({"step": "create_queue", "name": "tenant-a-data-backup"})),
        step(json!({"step": "create_queue", "name": "tenant-a-data-backup-dlq"})),
        step(
            json!({"step": "configure_backup_consumer", "queue": "tenant-a-data-backup",
            "worker": DERIVED, "dead_letter": "tenant-a-data-backup-dlq"}),
        ),
        step(json!({"step": "add_bucket_notification", "bucket": DERIVED,
            "queue": "tenant-a-data-backup"})),
        step(json!({"step": "set_multipart_lifecycle", "bucket": DERIVED})),
        step(
            json!({"step": "remove_publisher_slot", "store": "f".repeat(32),
            "id": "d".repeat(32), "slot": data_publisher::slot_for("tenant-a", &fingerprint)}),
        ),
    ] {
        assert!(
            tenancy::permit_step(&proof, &refused).is_err(),
            "{refused:?}"
        );
    }
    // The publisher's own slots pass; a longer name under its prefix does not.
    let remove = |slot: &str| {
        step(
            json!({"step": "remove_publisher_slot", "store": "f".repeat(32),
            "id": "d".repeat(32), "slot": slot}),
        )
    };
    assert_eq!(tenancy::permit_step(&proof, &remove(&slot)), Ok(()));
    assert!(
        tenancy::permit_step(
            &proof,
            &remove(&format!(
                "SPACE_TENANT_A_DATA_PUBLISH_PUBLISH_{}",
                "c".repeat(24)
            ))
        )
        .is_err()
    );

    // A backup upload binds the store's own key slot, `{STORE}_B2_KEY`: with only the derived
    // form `DATA_B2_SPACE_TENANT_A_DATA` reserved it is refused.
    let backup_upload = steps
        .iter()
        .find(|s| {
            matches!(
                s,
                Step::UploadDataWorker {
                    backup: Some(_),
                    ..
                }
            )
        })
        .expect("the plan uploads the Data Worker with its backup")
        .clone();
    assert_eq!(tenancy::permit_step(&proof, &backup_upload), Ok(()));
    let mut wrong_slot = proof.clone();
    for r in &mut wrong_slot.resources {
        if r.kind == Kind::Secret && r.id == "SPACE_TENANT_A_DATA_B2_KEY" {
            r.id = "DATA_B2_SPACE_TENANT_A_DATA".into();
        }
    }
    assert!(tenancy::permit_step(&wrong_slot, &backup_upload).is_err());

    // A proof without the store's name is the derived store's: the overridden names are not
    // its own.
    let mut unnamed = proof.clone();
    unnamed.data_store = None;
    assert!(
        steps
            .iter()
            .filter(|s| matches!(s, Step::UploadDataWorker { .. } | Step::CreateQueue { .. }))
            .all(|s| tenancy::permit_step(&unnamed, s).is_err())
    );
}

/// Without the override every name is as it always was: `tenant-a-data`, its B2 slot
/// `DATA_B2_TENANT_A_DATA`, publisher slots `DATA_R2_PUBLISH_{hash16}_…`, audit bucket
/// `tenant-a-jobs-audit`; on home `pigeon-data` and `DATA_B2_PIGEON_DATA`.
#[test]
fn without_the_override_every_name_is_unchanged() {
    use pigeon_capabilities::ingest::connections;
    let record = derived();
    assert_eq!(tenancy::profile_problem(&record), None);
    assert_eq!(
        record::validate(&record, &[], &rules()),
        Vec::<String>::new()
    );
    assert_eq!(data_store::store_name(&record), DERIVED);
    assert_eq!(data_store::store_override(&record), None);
    assert!(!data_store::overridden(&record));
    assert_eq!(data_store::b2_slot(&record), "DATA_B2_TENANT_A_DATA");
    assert_eq!(
        data_store::b2_slot_for(DERIVED, false),
        "DATA_B2_TENANT_A_DATA"
    );
    let hash = pigeon_ingest::datastore::sha256_hex(b"tenant-a");
    let prefix = format!("DATA_R2_PUBLISH_{}_", &hash[..16]);
    assert_eq!(data_publisher::slot_prefix(&record), prefix);
    let fingerprint = "c".repeat(64);
    assert_eq!(
        data_publisher::slot(&record, &fingerprint),
        data_publisher::slot_for("tenant-a", &fingerprint)
    );
    assert_eq!(
        data_publisher::slot_for("tenant-a", &fingerprint),
        format!("{prefix}{}", "c".repeat(24))
    );
    let mut no_jobs = tenant_value(None);
    no_jobs.as_object_mut().unwrap().remove("jobs");
    assert_eq!(
        pigeon_capabilities::jobs_audit::planned_bucket(&instance(no_jobs)).as_deref(),
        Some("tenant-a-jobs-audit")
    );
    assert_eq!(
        pigeon_capabilities::jobs_audit::default_bucket("tenant-a"),
        "tenant-a-jobs-audit"
    );
    assert_eq!(
        pigeon_capabilities::jobs_audit::record_default_bucket(&record),
        "tenant-a-jobs-audit"
    );

    let sources: Vec<String> = connections::owned_bindings(&record)
        .unwrap()
        .into_iter()
        .map(|b| b.slot)
        .collect();
    let app = data_ingest_runtime::application_name(DERIVED);
    let mut expected: Vec<(Kind, String)> = vec![
        (Kind::Worker, "space-tenant-a".into()),
        (Kind::Bucket, "space-tenant-a-site".into()),
        (Kind::Domain, "tenant-a.example.test".into()),
        (Kind::Worker, DERIVED.into()),
        (Kind::Bucket, DERIVED.into()),
        (Kind::Database, DERIVED.into()),
        (Kind::Database, "tenant-a-data-catalog".into()),
        (Kind::Queue, "tenant-a-data-backup".into()),
        (Kind::Queue, "tenant-a-data-backup-dlq".into()),
        (Kind::Bucket, "tenant-a-jobs-audit".into()),
        (Kind::ContainerApp, app),
        (Kind::SecretPrefix, prefix),
        (Kind::Secret, "DATA_B2_TENANT_A_DATA".into()),
        (Kind::Secret, sources[0].clone()),
        (Kind::SecretsStore, tenancy::STORE.into()),
    ];
    expected.sort();
    let mut claimed: Vec<(Kind, String)> = tenancy::resources(&record)
        .into_iter()
        .map(|r| (r.kind, r.id))
        .collect();
    claimed.sort();
    assert_eq!(claimed, expected);

    let steps = first_plan(&record);
    let names = step_names(&steps);
    assert!(
        names.iter().all(|n| !n.contains("space-tenant-a-data")),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n == DERIVED), "{names:?}");
    let proof = admitted().prepare(&record, &steps).unwrap();
    assert_eq!(proof.data_store, None);
    for s in steps.iter().filter(|s| !matches!(s, Step::Ok { .. })) {
        assert_eq!(tenancy::permit_step(&proof, s), Ok(()), "{s:?}");
    }
    assert!(
        !serde_json::to_value(&proof)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("data_store")
    );

    // A store spelled out as its derived name, without the override, is the same store.
    let mut spelled = tenant_value(None);
    spelled["data"]["store"] = json!(DERIVED);
    let spelled = instance(spelled);
    assert_eq!(
        record::validate(&spelled, &[], &rules()),
        Vec::<String>::new()
    );
    assert_eq!(data_store::store_name(&spelled), DERIVED);
    assert_eq!(data_store::b2_slot(&spelled), "DATA_B2_TENANT_A_DATA");

    // Home: `pigeon-data`, its key in `DATA_B2_PIGEON_DATA`.
    let home = instance(json!({
        "id": "home-a", "title": "home-a", "account": {"kind": "home"},
        "zones": ["example.test"], "data": {"placement": "own_worker"}, "version": 1
    }));
    assert_eq!(data_store::store_name(&home), "pigeon-data");
    assert_eq!(data_store::b2_slot(&home), "DATA_B2_PIGEON_DATA");
    assert!(!data_store::overridden(&home));
}

/// A proof made before stores had names of their own has no `data_store`: one without it
/// serializes exactly as before, so its hash is unchanged, and a stored proof without the key
/// reads back.
#[test]
fn a_proof_without_a_store_name_keeps_its_old_form_and_hash() {
    let old = json!({
        "account_id": ACCOUNT,
        "instance": "tenant-a",
        "record_version": 1,
        "revision": 3,
        "resources": [{"kind": "worker", "id": DERIVED}, {"kind": "bucket", "id": DERIVED}],
    });
    let proof: Proof = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(proof.data_store, None);
    assert_eq!(serde_json::to_value(&proof).unwrap(), old);
    // Byte for byte, in the struct's field order, as a proof made before was written.
    assert_eq!(
        serde_json::to_string(&proof).unwrap(),
        format!(
            r#"{{"account_id":"{ACCOUNT}","instance":"tenant-a","record_version":1,"revision":3,"resources":[{{"kind":"worker","id":"{DERIVED}"}},{{"kind":"bucket","id":"{DERIVED}"}}]}}"#
        )
    );

    // The reviewed digest is the hash of exactly the old form.
    let group = admitted();
    let reviewed = tenancy::Reviewed::new(&group, proof.clone(), 7);
    let before = pigeon_core::oauth::hash(
        &json!({"plan": "base", "shared_sites": {"proof": old, "linked_ms": 7}}).to_string(),
    );
    assert_eq!(tenancy::digest("base", &reviewed), before);

    // A named store is a field of its own, so it changes the hash.
    let mut named = proof;
    named.data_store = Some(STORE.into());
    let value = serde_json::to_value(&named).unwrap();
    assert_eq!(value["data_store"], json!(STORE));
    let renamed = tenancy::Reviewed::new(&group, named.clone(), 7);
    assert_ne!(tenancy::digest("base", &renamed), before);
    let back: Proof = serde_json::from_value(value).unwrap();
    assert_eq!(back, named);
}

/// Whether `problems` has one containing `words`.
fn has(problems: &[String], words: &str) -> bool {
    problems.iter().any(|p| p.contains(words))
}

fn problems_of(value: Value) -> Vec<String> {
    record::validate(&instance(value), &[], &rules())
}

/// The record's `data.store` and `data.store_override` are refused unless the store may carry
/// that name: another name needs the override; the platform's names, home, an inline store,
/// another capability's settings, and a malformed, too short or too long name are refused; a
/// name a sibling reserves is refused at the tenancy proposal, naming the owner.
#[test]
fn a_store_name_the_store_may_not_carry_is_refused() {
    // Another name without the override.
    let mut v = tenant_value(Some(STORE));
    v["data"].as_object_mut().unwrap().remove("store_override");
    v["jobs"]["audit_bucket"] = json!("tenant-a-jobs-audit");
    let found = problems_of(v);
    assert!(has(&found, "set store_override"), "{found:?}");

    // The platform's names, even with the override.
    for name in ["pigeon-data", "pigeon-x"] {
        let found = problems_of(tenant_value(Some(name)));
        assert!(has(&found, "pigeon-"), "{name}: {found:?}");
    }

    // On home.
    let home = json!({
        "id": "home-a", "title": "home-a", "account": {"kind": "home"},
        "zones": ["example.test"],
        "data": {"placement": "own_worker", "store": STORE, "store_override": true},
        "version": 1
    });
    let found = problems_of(home.clone());
    assert!(has(&found, "takes no store_override"), "{found:?}");
    assert_eq!(data_store::store_name(&instance(home)), "pigeon-data");

    // Inline.
    let mut v = tenant_value(Some(STORE));
    v["shared_sites"] = json!(false);
    v["data"] = json!({"placement": "inline", "store": STORE, "store_override": true});
    v.as_object_mut().unwrap().remove("jobs");
    let found = problems_of(v.clone());
    assert!(has(&found, "inline data store"), "{found:?}");
    assert_eq!(data_store::store_name(&instance(v)), DERIVED);

    // Under another capability: Data email (at `data.email`) or Jobs.
    for (capability, field) in [
        ("data-email", "store"),
        ("data-email", "store_override"),
        ("jobs", "store"),
        ("jobs", "store_override"),
    ] {
        let mut v = tenant_value(None);
        let value = if field == "store" {
            json!(STORE)
        } else {
            json!(true)
        };
        if capability == "jobs" {
            v["jobs"][field] = value;
        } else {
            v["data"]["email"] =
                json!({"domain": "tenant-a.example.test", "addresses": [{"local": "user"}]});
            v["data"]["email"][field] = value;
        }
        let record = instance(v);
        assert_eq!(data_store::store_name(&record), DERIVED);
        let misplaced = pigeon_capabilities::console::options::misplaced(&record);
        assert!(
            misplaced
                .iter()
                .any(|p| p.capability == capability && p.path == field),
            "{capability}.{field}: {misplaced:?}"
        );
        let found = record::validate(&record, &[], &rules());
        assert!(has(&found, "does not accept"), "{found:?}");
    }

    // Malformed, too short, too long; 52 characters is the longest.
    assert_eq!(data_store::STORE_NAME_MAX, 52);
    for name in [
        "Space_A".to_string(),
        "ab".into(),
        "-space-a".into(),
        "space-a-".into(),
        "s".repeat(53),
    ] {
        assert!(data_store::store_name_invalid(&name).is_some(), "{name}");
        let found = problems_of(tenant_value(Some(&name)));
        assert!(has(&found, "must be 3 to 52"), "{name}: {found:?}");
    }
    let longest = format!("space-{}", "a".repeat(46));
    assert_eq!(longest.len(), 52);
    assert_eq!(data_store::store_name_invalid(&longest), None);
    let record = instance(tenant_value(Some(&longest)));
    assert_eq!(
        record::validate(&record, &[], &rules()),
        Vec::<String>::new()
    );
    assert_eq!(data_store::store_name(&record), longest);
    // Its longest names still fit: the dead-letter queue, and the publisher slots.
    assert!(pigeon_ingest::datastore::backup_dlq(&longest).len() <= 63);
    assert!(data_publisher::slot(&record, &"c".repeat(64)).len() <= 52 + "_PUBLISH_".len() + 24);

    // A name a sibling holds is refused at the proposal, naming the owner.
    let record = overridden();
    for kind in [Kind::Worker, Kind::Bucket, Kind::Database] {
        let mut group = admitted();
        group.admit("tenant-b", group.revision).unwrap();
        group.claims.push(Claim {
            resource: Resource {
                kind,
                id: STORE.into(),
            },
            owner: "tenant-b".into(),
            provider_id: None,
        });
        let why = group.prepare(&record, &[]).unwrap_err();
        assert!(why.contains("reserved by instance tenant-b"), "{why}");
    }
    // And the sibling's own store name, reserved by its apply, keeps a tenant out of it.
    let mut group = admitted();
    group.admit("tenant-b", group.revision).unwrap();
    let mut b = tenant_value(Some(STORE));
    b["id"] = json!("tenant-b");
    b["title"] = json!("tenant-b");
    b["worker"] = json!("space-tenant-b");
    b["sites"][0]["bucket"] = json!("space-tenant-b-site");
    b["sites"][0]["targets"][0]["hostname"] = json!("tenant-b.example.test");
    b["repo"]["full_name"] = json!("fixture/tenant-b");
    b["data"]["ingest"]["connections"]["b2-example"]["bucket"] = json!("example-source-bucket");
    let b = instance(b);
    let proof = group.prepare(&b, &[]).unwrap();
    group.reserve(&b, &proof, "b-apply").unwrap();
    assert!(group.finish("b-apply"));
    let why = group.prepare(&record, &[]).unwrap_err();
    assert!(why.contains("reserved by instance tenant-b"), "{why}");
}

/// Setting `data.store` with the override to the name the store already has changes nothing:
/// no problems, and every name, slot and proof as before.
#[test]
fn an_override_to_the_derived_name_changes_nothing() {
    let plain = derived();
    let mut v = tenant_value(None);
    v["data"]["store"] = json!(DERIVED);
    v["data"]["store_override"] = json!(true);
    let same = instance(v);
    assert_eq!(record::validate(&same, &[], &rules()), Vec::<String>::new());
    assert_eq!(tenancy::profile_problem(&same), None);
    assert_eq!(data_store::store_name(&same), DERIVED);
    assert_eq!(data_store::b2_slot(&same), data_store::b2_slot(&plain));
    assert_eq!(
        data_publisher::slot_prefix(&same),
        data_publisher::slot_prefix(&plain)
    );
    assert_eq!(tenancy::resources(&same), tenancy::resources(&plain));
    let steps = first_plan(&plain);
    assert_eq!(first_plan(&same), steps);
    let group = admitted();
    assert_eq!(
        group.prepare(&same, &steps).unwrap(),
        group.prepare(&plain, &steps).unwrap()
    );
}

/// Publisher slot cleanup removes only this store's own earlier slots: exactly its prefix and
/// 24 hex characters, never a sibling store's whose name starts with this one's
/// (`space-tenant-a-data-publish` has slots `SPACE_TENANT_A_DATA_PUBLISH_PUBLISH_…`).
#[test]
fn stale_publisher_slots_are_only_the_stores_own() {
    let record = overridden();
    let current = data_publisher::slot(&record, &"c".repeat(64));
    let stale = data_publisher::slot(&record, &"d".repeat(64));
    let sibling = format!("SPACE_TENANT_A_DATA_PUBLISH_PUBLISH_{}", "e".repeat(24));
    let mut sibling_value = tenant_value(Some("space-tenant-a-data-publish"));
    sibling_value["id"] = json!("tenant-b");
    let sibling_record = instance(sibling_value);
    assert_eq!(
        data_publisher::slot(&sibling_record, &"e".repeat(64)),
        sibling
    );
    let listed = json!([
        {"id": "1", "name": current},
        {"id": "2", "name": stale},
        {"id": "3", "name": sibling},
        {"id": "4", "name": format!("SPACE_TENANT_A_DATA_PUBLISH_{}", "D".repeat(24))},
        {"id": "5", "name": format!("SPACE_TENANT_A_DATA_PUBLISH_{}", "d".repeat(23))},
        {"id": "6", "name": data_publisher::slot_for("tenant-a", &"d".repeat(64))},
        {"id": "", "name": data_publisher::slot(&record, &"f".repeat(64))},
    ]);
    assert_eq!(
        data_publisher::stale_slots(&listed, &record, &current),
        vec![("2".to_string(), stale.clone())]
    );
    // The sibling's own cleanup finds its slot, never this store's.
    assert_eq!(
        data_publisher::stale_slots(&listed, &sibling_record, &"x".repeat(8)),
        vec![("3".to_string(), sibling.clone())]
    );
    // Without the override, cleanup is by the hashed prefix as before.
    let plain = derived();
    assert_eq!(
        data_publisher::stale_slots(&listed, &plain, &current),
        vec![(
            "6".to_string(),
            data_publisher::slot_for("tenant-a", &"d".repeat(64))
        )]
    );
}

/// The incumbent `home-a` of account A with an overridden store in its own Worker, and the
/// ledger of what its apply created.
fn moving_value() -> Value {
    json!({
        "id": "home-a",
        "title": "home-a",
        "account": {"kind": "linked", "account_id": ACCOUNT},
        "zones": ["example.test"],
        "site": {"publishing": {"state": "enabled", "site": "blog"}},
        "repo": {"kind": "github", "full_name": "fixture/home-a"},
        "worker": "home-a",
        "worker_override": true,
        "sites": [{"name": "blog", "bucket": "example-site-bucket", "bucket_override": true,
            "targets": [{"kind": "domain", "hostname": "example.test"}]}],
        "data": {"placement": "own_worker", "store": "space-home-a-data", "store_override": true},
        "version": 3
    })
}

/// An account move and the zone move after it keep the store's own name: what the move plans
/// for the source's Data names, the names the destination reserves for the moved instance (the
/// zone move's copy writes only those), and the moved record.
#[test]
fn a_moved_store_keeps_its_own_name() {
    use pigeon_capabilities::instances::account_move;
    use pigeon_capabilities::instances::tenancy::Adoption;

    let record = instance(moving_value());
    let store = "space-home-a-data";
    assert_eq!(data_store::store_name(&record), store);
    assert_eq!(
        record::validate(&record, &[], &rules()),
        Vec::<String>::new()
    );

    // A store in its own Worker does not move as a whole yet; what moves of it, its bucket and
    // D1 (copied by the zone move), is named by the store's own name.
    assert!(
        account_move::move_problem(&record).is_some_and(|why| why.contains("does not move yet"))
    );

    // The source's Data names are the store's own: the move plans for them, and refuses a
    // derived `home-a-data` it has no step for.
    let ledger = Ledger {
        workers: vec![("home-a".into(), "full".into())],
        buckets: vec!["example-site-bucket".into(), store.into()],
        databases: vec![store.into()],
        domains: vec!["example.test".into()],
        ..Ledger::default()
    };
    let fates = account_move::fates(&record, &ledger).unwrap();
    for kind in ["bucket", "database"] {
        assert!(
            fates.iter().any(|f| f.what == kind && f.name == store),
            "{kind}: {fates:?}"
        );
    }
    let mut derived_ledger = ledger.clone();
    derived_ledger.databases = vec!["home-a-data".into()];
    assert!(account_move::fates(&record, &derived_ledger).is_err());

    // The moved record names the destination and keeps the store's name.
    let moved = account_move::moved_record(
        &record,
        OTHER_ACCOUNT,
        "home-a-stage",
        "example-stage-bucket",
    )
    .unwrap();
    assert_eq!(data_store::store_name(&moved), store);
    assert_eq!(data_store::b2_slot(&moved), "SPACE_HOME_A_DATA_B2_KEY");
    assert_eq!(
        data_publisher::slot_prefix(&moved),
        "SPACE_HOME_A_DATA_PUBLISH_"
    );

    // The destination reserves the store's own names for the moved resident: the names the
    // zone move's copy checks and writes.
    let incumbent = instance(json!({
        "id": "incumbent-a",
        "title": "incumbent-a",
        "account": {"kind": "linked", "account_id": OTHER_ACCOUNT},
        "zones": ["example-b.test"],
        "site": {"publishing": {"state": "enabled", "site": "public"}},
        "worker": "incumbent-a",
        "sites": [{"name": "public", "bucket": "example-incumbent-bucket",
                   "targets": [{"kind": "domain", "hostname": "example-b.test"}]}],
        "version": 5
    }));
    let mut destination = Group::with_incumbent(
        &incumbent,
        &Ledger {
            workers: vec![("incumbent-a".into(), "full".into())],
            buckets: vec!["example-incumbent-bucket".into()],
            domains: vec!["example-b.test".into()],
            ..Ledger::default()
        },
        None,
    )
    .unwrap();
    let staged = [
        Resource {
            kind: Kind::Worker,
            id: "home-a-stage".into(),
        },
        Resource {
            kind: Kind::Bucket,
            id: "example-stage-bucket".into(),
        },
    ];
    destination
        .reserve_stage(
            "incumbent-a",
            "home-a",
            &staged,
            destination.revision,
            "stage",
        )
        .unwrap();
    assert!(destination.finish("stage"));
    let mut applied = ledger.clone();
    applied.workers.push((store.into(), "data".into()));
    let mut source = Group::with_incumbent(&record, &applied, None).unwrap();
    assert!(
        tenancy::incumbent_resources(&record)
            .iter()
            .all(|r| !r.id.starts_with("home-a-data"))
    );
    let from = source
        .release_moved("home-a", OTHER_ACCOUNT, source.revision, 10)
        .unwrap();
    destination
        .admit_moved(
            &moved,
            &from,
            &staged,
            destination.revision,
            Adoption {
                linked_ms: 0,
                ledger_digest: "ledger".into(),
                evidence_digest: "receipt".into(),
                converted_ms: 10,
            },
        )
        .unwrap();
    for kind in [Kind::Worker, Kind::Bucket, Kind::Database] {
        let resource = Resource {
            kind,
            id: store.into(),
        };
        assert!(destination.resident_owns("home-a", &resource), "{kind:?}");
    }
    assert!(destination.resident_owns(
        "home-a",
        &Resource {
            kind: Kind::Database,
            id: "space-home-a-data-catalog".into(),
        }
    ));
    for kind in [Kind::Worker, Kind::Bucket, Kind::Database] {
        let resource = Resource {
            kind,
            id: "home-a-data".into(),
        };
        assert!(destination.owner(&resource).is_none(), "{kind:?}");
    }
    // The departed source keeps the store's own name reserved.
    let departed = serde_json::to_string(&source.departed).unwrap();
    assert!(departed.contains(store), "{departed}");
}

/// A store once created is never renamed in place: with the derived store in the ledger,
/// setting `data.store` to another name is refused, and the plan writes nothing under the new
/// name. Before any store exists the name may be set; keeping the store's name, or spelling it
/// out with the override, changes nothing.
#[test]
fn an_existing_store_is_never_renamed() {
    let created = |store: &str| Ledger {
        databases: vec![store.into(), pigeon_ingest::datastore::catalog_name(store)],
        buckets: vec![store.into()],
        workers: vec![(store.into(), "data".into())],
        ..Ledger::default()
    };
    assert_eq!(data_plan::created_stores(&created(DERIVED)), [DERIVED]);

    // Renamed after the store exists: refused, by the record check and by the plan.
    let renamed = overridden();
    let why = record::store_rename(&renamed, &created(DERIVED)).expect("a rename is refused");
    assert!(why.contains(DERIVED) && why.contains(STORE), "{why}");
    let seen = data_plan::SeenData {
        artifact: Some("artifact".into()),
        bucket_exists: true,
        database: Some("db".into()),
        ..data_plan::SeenData::default()
    };
    let steps = data_plan::data_steps(&renamed, &seen, &created(DERIVED), None);
    assert!(steps.iter().any(Step::stops), "{steps:#?}");
    assert!(
        steps
            .iter()
            .any(|s| matches!(s, Step::Blocked { why: w } if *w == why)),
        "{steps:#?}"
    );
    assert!(
        step_names(&steps).iter().all(|n| !n.contains(STORE)),
        "{steps:#?}"
    );
    // Back from an overridden store to the derived name is a rename too.
    let back = record::store_rename(&derived(), &created(STORE)).expect("a rename is refused");
    assert!(back.contains(STORE), "{back}");

    // Before the store exists, any valid name may be set.
    assert_eq!(record::store_rename(&renamed, &Ledger::default()), None);
    let site_only = Ledger {
        buckets: vec!["space-tenant-a-site".into()],
        workers: vec![("space-tenant-a".into(), "site".into())],
        ..Ledger::default()
    };
    assert_eq!(record::store_rename(&renamed, &site_only), None);
    assert!(first_plan(&renamed).iter().all(|s| !s.stops()));

    // The store under its own name, and the derived store unchanged, are no renames.
    assert_eq!(record::store_rename(&renamed, &created(STORE)), None);
    assert_eq!(record::store_rename(&derived(), &created(DERIVED)), None);

    // The override set to the store's current, derived name changes nothing.
    let mut v = tenant_value(None);
    v["data"]["store"] = json!(DERIVED);
    v["data"]["store_override"] = json!(true);
    assert_eq!(record::store_rename(&instance(v), &created(DERIVED)), None);
}
