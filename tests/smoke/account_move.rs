//! An instance account move and its zone move (docs/plans/instance-account-move.md).
//! Placeholders only.

use pigeon_capabilities::instances::{
    account_move::{self, Pinned, Request, StageFacts},
    plan::{Ledger, Step},
    record::Instance,
    tenancy::{Group, IncumbentReview, Kind, Resource},
    zone_move::{self, DnsRecord, ZoneState},
};
use serde_json::{Value, json};

const FROM: &str = "00000000000000000000000000000001";
const TO: &str = "00000000000000000000000000000002";
const ZONE: &str = "example.test";
const ZONE_ID: &str = "0123456789abcdef0123456789abcdef";
const STAGE_WORKER: &str = "home-a-stage";
const STAGE_BUCKET: &str = "example-stage-bucket";

fn res(kind: Kind, id: &str) -> Resource {
    Resource {
        kind,
        id: id.into(),
    }
}

fn moving() -> Instance {
    serde_json::from_value(json!({
        "id": "home-a",
        "title": "home-a",
        "account": {"kind": "linked", "account_id": FROM},
        "zones": [ZONE],
        "site": {"publishing": {"state": "enabled", "site": "blog"}},
        "worker": "home-a",
        "sites": [{
            "name": "blog", "bucket": "example-site-bucket", "jurisdiction": "eu",
            "targets": [
                {"kind": "domain", "hostname": ZONE},
                {"kind": "domain", "hostname": "www.example.test"}
            ]
        }],
        "data": {"placement": "inline", "email": {"addresses": [{"local": "user"}]}},
        "version": 3
    }))
    .unwrap()
}

fn incumbent_b() -> Instance {
    serde_json::from_value(json!({
        "id": "incumbent-a",
        "title": "incumbent-a",
        "account": {"kind": "linked", "account_id": TO},
        "zones": ["example-b.test"],
        "site": {"publishing": {"state": "enabled", "site": "public"}},
        "worker": "incumbent-a",
        "sites": [{"name": "public", "bucket": "example-incumbent-bucket",
                   "targets": [{"kind": "domain", "hostname": "example-b.test"}]}],
        "version": 5
    }))
    .unwrap()
}

fn source_ledger(record: &Instance) -> Ledger {
    let data = pigeon_capabilities::data_store::store_name(record);
    Ledger {
        workers: vec![("home-a".into(), "full".into())],
        buckets: vec!["example-site-bucket".into(), data.clone()],
        databases: vec![data],
        domains: vec![ZONE.into(), "www.example.test".into()],
        email_zones: vec![ZONE.into()],
        ..Ledger::default()
    }
}

fn stamp() -> IncumbentReview {
    IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 2,
    }
}

/// Account A with `home-a` as its reviewed incumbent and one Sites tenant; account B with its
/// own incumbent and a completed stage of `home-a`'s site.
fn accounts() -> (Instance, Ledger, Group, Instance, Group) {
    let record = moving();
    let ledger = source_ledger(&record);
    let mut source = Group::with_incumbent(&record, &ledger, None).unwrap();
    {
        let owner = source.incumbent.as_mut().unwrap();
        owner.review = Some(stamp());
        owner.record_version = record.version;
        owner.zones = [ZONE_ID.to_string()].into();
        owner.zone_names = [ZONE.to_string()].into();
    }
    source.admit("tenant-a", source.revision).unwrap();

    let destination_record = incumbent_b();
    let destination_ledger = Ledger {
        workers: vec![("incumbent-a".into(), "full".into())],
        buckets: vec!["example-incumbent-bucket".into()],
        domains: vec!["example-b.test".into()],
        ..Ledger::default()
    };
    let mut destination =
        Group::with_incumbent(&destination_record, &destination_ledger, None).unwrap();
    let staged = [
        res(Kind::Worker, STAGE_WORKER),
        res(Kind::Bucket, STAGE_BUCKET),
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
    (record, ledger, source, destination_record, destination)
}

fn stage() -> StageFacts {
    StageFacts {
        source: "home-a".into(),
        source_account: FROM.into(),
        destination: "incumbent-a".into(),
        destination_account: TO.into(),
        worker: STAGE_WORKER.into(),
        bucket: STAGE_BUCKET.into(),
        site: "blog".into(),
        live_release: "release-1".into(),
        receipt_digest: "receipt".into(),
    }
}

fn pinned(source: &Group, destination: &Group) -> Pinned {
    Pinned {
        request: Request {
            instance: "home-a".into(),
            destination: "incumbent-a".into(),
            stage: "stage-approval".into(),
        },
        version: 3,
        from: FROM.into(),
        to: TO.into(),
        link_digest: "link".into(),
        destination_version: 5,
        destination_linked_ms: 1,
        source_revision: source.revision,
        destination_revision: destination.revision,
        stage_digest: "receipt".into(),
    }
}

#[test]
fn account_move_releases_the_source_and_adopts_the_stage_in_the_destination() {
    let (record, ledger, source, destination_record, destination) = accounts();
    assert_eq!(account_move::move_problem(&record), None);
    let pin = pinned(&source, &destination);
    let moved = account_move::transition(
        &pin,
        &record,
        &ledger,
        &destination_record,
        &source,
        &destination,
        &stage(),
        10,
    )
    .unwrap();

    // The record names B, one version on, served by the staged Worker and bucket.
    assert_eq!(
        pigeon_capabilities::instances::tenancy::linked_id(&moved.record),
        Some(TO)
    );
    assert_eq!(moved.record.version, 4);
    assert_eq!(moved.record.worker.as_deref(), Some(STAGE_WORKER));
    assert!(
        moved
            .record
            .sites
            .iter()
            .all(|site| site.bucket == STAGE_BUCKET)
    );
    assert!(
        moved
            .ledger
            .workers
            .iter()
            .any(|(name, digest)| name == STAGE_WORKER && digest == "staged-preview")
    );

    // A: no incumbent, the tenant and every claim untouched, the footprint departed.
    assert!(moved.source.incumbent.is_none());
    assert!(moved.source.members.contains("tenant-a"));
    assert_eq!(moved.source.claims, source.claims);
    assert_eq!(moved.source.departed.len(), 1);
    assert_eq!(moved.source.departed[0].account, TO);

    // B: the incumbent stays; home-a is a resident with the staged claims and its data names.
    assert_eq!(
        moved.destination.incumbent.as_ref().unwrap().instance,
        "incumbent-a"
    );
    let resident = moved.destination.entry("home-a").unwrap();
    assert!(resident.review.is_none());
    assert!(resident.arriving.contains(ZONE));
    let data = pigeon_capabilities::data_store::store_name(&moved.record);
    for resource in [res(Kind::Bucket, &data), res(Kind::Database, &data)] {
        assert!(moved.destination.resident_owns("home-a", &resource));
    }
    assert!(
        !moved
            .destination
            .resident_owns("incumbent-a", &res(Kind::Bucket, &data))
    );

    // Every source resource has a later step.
    for name in ["home-a", "example-site-bucket", ZONE, "www.example.test"] {
        assert!(moved.fates.iter().any(|fate| fate.name == name), "{name}");
    }
    assert_eq!(moved.receipt.live_release, "release-1");
}

#[test]
fn account_move_refuses_a_changed_pin_or_an_orphaned_resource() {
    let (record, ledger, source, destination_record, destination) = accounts();
    let run = |pin: &Pinned, ledger: &Ledger, stage: &StageFacts| {
        account_move::transition(
            pin,
            &record,
            ledger,
            &destination_record,
            &source,
            &destination,
            stage,
            10,
        )
        .map(|_| ())
    };
    let pin = pinned(&source, &destination);
    run(&pin, &ledger, &stage()).unwrap();

    let mut other = stage();
    other.receipt_digest = "other".into();
    assert!(run(&pin, &ledger, &other).is_err());
    let mut other = stage();
    other.site = "elsewhere".into();
    assert!(run(&pin, &ledger, &other).is_err());
    let mut other = stage();
    other.worker = "unreserved-stage".into();
    assert!(run(&pin, &ledger, &other).is_err());

    let mut stale = pin.clone();
    stale.destination_revision += 1;
    assert!(run(&stale, &ledger, &stage()).is_err());
    let mut same = pin.clone();
    same.to = FROM.into();
    assert!(run(&same, &ledger, &stage()).is_err());

    // A zone inside one the destination's incumbent holds is refused.
    let mut overlapping = destination.clone();
    overlapping.incumbent.as_mut().unwrap().zone_names = ["mail.example.test".into()].into();
    assert!(
        account_move::transition(
            &pin,
            &record,
            &ledger,
            &destination_record,
            &source,
            &overlapping,
            &stage(),
            10,
        )
        .unwrap_err()
        .contains("overlaps")
    );

    // A queue or Jobs bucket would be left without a step.
    let mut orphan = ledger.clone();
    orphan.queues.push("home-a-queue".into());
    assert!(
        run(&pin, &orphan, &stage())
            .unwrap_err()
            .contains("no planned step")
    );
    let mut orphan = ledger.clone();
    orphan.buckets.push("example-other-bucket".into());
    assert!(run(&pin, &orphan, &stage()).is_err());

    let mut shared = serde_json::to_value(&record).unwrap();
    shared["shared_sites"] = json!(true);
    let shared: Instance = serde_json::from_value(shared).unwrap();
    assert!(account_move::move_problem(&shared).is_some());
}

#[test]
fn departed_names_stay_reserved_in_the_source() {
    let (record, ledger, source, destination_record, destination) = accounts();
    let moved = account_move::transition(
        &pinned(&source, &destination),
        &record,
        &ledger,
        &destination_record,
        &source,
        &destination,
        &stage(),
        10,
    )
    .unwrap();
    let tenant: Instance = serde_json::from_value(json!({
        "id": "tenant-a",
        "title": "tenant-a",
        "account": {"kind": "linked", "account_id": FROM},
        "shared_sites": true,
        "zones": [ZONE],
        "data": {"placement": "own_worker",
                 "email": {"domain": "tenant-a.example.test", "addresses": [{"local": "user"}]}}
    }))
    .unwrap();
    // The departed instance's zone still keeps a tenant's mail out of it.
    let why = moved.source.prepare(&tenant, &[]).unwrap_err();
    assert!(why.contains("reserved"), "{why}");
    let mut elsewhere = tenant.clone();
    elsewhere.zones = vec!["example-c.test".into()];
    let mut value = serde_json::to_value(&elsewhere).unwrap();
    value["data"]["email"]["domain"] = json!("tenant-a.example-c.test");
    let elsewhere: Instance = serde_json::from_value(value).unwrap();
    moved.source.prepare(&elsewhere, &[]).unwrap();
    // A second move of the same instance out of A is refused: it is no longer there.
    let mut again = moved.source.clone();
    assert!(
        again
            .release_moved("home-a", TO, moved.source.revision, 11)
            .is_err()
    );
}

#[test]
fn reviewed_resident_mail_steps_stay_in_its_zone_and_worker() {
    let (record, ledger, source, destination_record, destination) = accounts();
    let moved = account_move::transition(
        &pinned(&source, &destination),
        &record,
        &ledger,
        &destination_record,
        &source,
        &destination,
        &stage(),
        10,
    )
    .unwrap();
    let mail = |group: &Group, step: Step| group.prepare(&moved.record, &[step]).map(|_| ());
    let routing = || Step::EnableEmailRouting {
        zone: ZONE.into(),
        zone_id: ZONE_ID.into(),
        adds: vec![],
    };
    // Unreviewed, nothing in the zone plans.
    assert!(mail(&moved.destination, routing()).is_err());

    let mut reviewed = moved.destination.clone();
    {
        let resident = reviewed
            .residents
            .iter_mut()
            .find(|r| r.instance == "home-a")
            .unwrap();
        resident.review = Some(stamp());
        resident.record_version = moved.record.version;
        resident.zones = [ZONE_ID.to_string()].into();
        resident.zone_names = [ZONE.to_string()].into();
        resident.arriving.clear();
    }
    mail(&reviewed, routing()).unwrap();
    mail(
        &reviewed,
        Step::SetCatchAll {
            zone: ZONE.into(),
            zone_id: ZONE_ID.into(),
            worker: STAGE_WORKER.into(),
        },
    )
    .unwrap();
    for refused in [
        Step::EnableEmailRouting {
            zone: "example-b.test".into(),
            zone_id: "f".repeat(32),
            adds: vec![],
        },
        Step::SetCatchAll {
            zone: ZONE.into(),
            zone_id: ZONE_ID.into(),
            worker: "incumbent-a".into(),
        },
    ] {
        assert!(mail(&reviewed, refused.clone()).is_err(), "{refused:?}");
    }
}

#[test]
fn account_move_approvals_are_never_delegated() {
    use pigeon_core::approval_grant::{ACCOUNT_MOVE_KIND, never, never_kind};
    assert!(never_kind(ACCOUNT_MOVE_KIND));
    assert!(never(account_move::APPLY));
    assert!(never(zone_move::APPLY));
}

fn record(kind: &str, name: &str, content: &str) -> DnsRecord {
    DnsRecord {
        kind: kind.into(),
        name: name.into(),
        content: content.into(),
        ttl: 1,
        proxied: None,
        priority: None,
        managed: false,
    }
}

#[test]
fn zone_move_recreates_only_portable_records_and_never_overwrites() {
    let mut managed = record("CNAME", "managed.example.test", "target.example.test");
    managed.managed = true;
    let snapshot = vec![
        record("SOA", ZONE, "ns.example.test"),
        record("NS", ZONE, "ns.example.test"),
        record("A", ZONE, "192.0.2.1"),
        record("MX", ZONE, "route1.mx.cloudflare.net"),
        record("TXT", ZONE, "v=spf1 include:_spf.mx.cloudflare.net ~all"),
        record("TXT", "cf2024-1._domainkey.example.test", "v=DKIM1"),
        record("TXT", ZONE, "site-verification=placeholder"),
        record("CNAME", "docs.example.test", "target.example.test"),
        record("A", "mail.example.test", "192.0.2.2"),
        managed,
    ];
    let wanted = zone_move::portable(&snapshot, ZONE, &[ZONE.into()]);
    let kept: Vec<_> = wanted
        .iter()
        .map(|r| (r.kind.as_str(), r.name.as_str()))
        .collect();
    assert_eq!(
        kept,
        vec![
            ("TXT", ZONE),
            ("CNAME", "docs.example.test"),
            ("A", "mail.example.test"),
        ]
    );

    // In a destination that already holds one of them and a different CNAME at another name.
    let seen = vec![
        record("TXT", ZONE, "site-verification=placeholder"),
        record("CNAME", "mail.example.test", "elsewhere.example.test"),
    ];
    let actions = zone_move::dns_actions(&wanted, &seen);
    assert_eq!(actions.present, 1);
    assert_eq!(
        actions.create,
        vec![record("CNAME", "docs.example.test", "target.example.test")]
    );
    assert_eq!(actions.conflicts.len(), 1);
    assert!(actions.conflicts[0].contains("mail.example.test"));
    // Run again once created, nothing is left to do.
    let mut after = seen.clone();
    after.extend(actions.create.iter().cloned());
    let again = zone_move::dns_actions(&wanted, &after);
    assert!(again.create.is_empty());
    assert_eq!(again.present, 2);

    let from_api = DnsRecord::from_api(&json!({
        "type": "CNAME", "name": "WWW.example.test", "content": "home-a.example.test",
        "ttl": 1, "proxied": true, "meta": {"origin_worker_id": "fixture"}
    }))
    .unwrap();
    assert!(from_api.managed);
    assert_eq!(from_api.name, "www.example.test");
}

#[test]
fn zone_move_copy_statements_are_idempotent_and_bounded() {
    assert_eq!(
        zone_move::idempotent_create("CREATE TABLE messages (id TEXT PRIMARY KEY, body TEXT)")
            .unwrap(),
        "CREATE TABLE IF NOT EXISTS messages (id TEXT PRIMARY KEY, body TEXT)"
    );
    assert_eq!(
        zone_move::idempotent_create("CREATE UNIQUE INDEX by_key ON messages(id)").unwrap(),
        "CREATE UNIQUE INDEX IF NOT EXISTS by_key ON messages(id)"
    );
    let kept = "CREATE TABLE IF NOT EXISTS t (a)";
    assert_eq!(zone_move::idempotent_create(kept).unwrap(), kept);
    for refused in [
        "CREATE TRIGGER t AFTER INSERT ON m BEGIN SELECT 1; END",
        "CREATE VIEW v AS SELECT 1",
        "CREATE VIRTUAL TABLE f USING fts5(body)",
        "CREATE TABLE k (a PRIMARY KEY) WITHOUT ROWID",
    ] {
        assert!(zone_move::idempotent_create(refused).is_err(), "{refused}");
    }

    let columns: Vec<String> = ["id", "body", "size"].map(String::from).into();
    let rows: Vec<Value> = (0..65)
        .map(|n| json!({"id": format!("m{n}"), "body": "placeholder", "size": n}))
        .collect();
    let batches = zone_move::insert_batches("messages", &columns, &rows).unwrap();
    assert!(batches.iter().all(
        |(sql, params)| sql.starts_with("INSERT OR IGNORE INTO \"messages\"")
            && params.len() <= zone_move::MAX_PARAMS
    ));
    assert_eq!(
        batches.iter().map(|(_, p)| p.len()).sum::<usize>(),
        rows.len() * columns.len()
    );
    assert!(zone_move::insert_batches("messages; DROP", &columns, &rows).is_err());
    assert!(
        zone_move::insert_batches("messages", &columns, &[json!({"id": "x", "body": [1]})])
            .is_err()
    );

    // Verification: every source row must be held exactly.
    assert_eq!(zone_move::missing_rows(&rows, &rows, &columns), 0);
    let mut changed = rows.clone();
    changed[3]["body"] = json!("different");
    assert_eq!(zone_move::missing_rows(&rows, &changed, &columns), 1);
    assert_eq!(zone_move::missing_rows(&rows, &rows[..60], &columns), 5);
}

#[test]
fn zone_move_checklist_orders_the_owner_steps() {
    let names = |s: &ZoneState| -> Vec<(String, String)> {
        zone_move::checklist(s)
            .iter()
            .map(|item| {
                (
                    item["step"].as_str().unwrap().to_string(),
                    item["status"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let start = ZoneState {
        zone: ZONE.into(),
        snapshot: true,
        in_source: true,
        ..ZoneState::default()
    };
    let steps = names(&start);
    let order: Vec<_> = steps.iter().map(|(step, _)| step.as_str()).collect();
    let at = |step: &str| order.iter().position(|s| *s == step).unwrap();
    assert!(at("snapshot") < at("copy"));
    assert!(at("copy") < at("destination"));
    assert!(at("destination") < at("registrar"));
    assert!(at("registrar") < at("recreate"));
    assert!(at("recreate") < at("apply"));
    assert!(at("apply") < at("verify"));
    assert!(steps.iter().any(|(s, v)| s == "snapshot" && v == "done"));
    assert!(
        steps
            .iter()
            .any(|(s, v)| s == "registrar" && v == "pending")
    );

    let done = ZoneState {
        zone: ZONE.into(),
        linked: true,
        reviewed: true,
        snapshot: true,
        in_source: false,
        destination_status: Some("active".into()),
        copied: Some(json!({})),
        destinations: vec![("user@example.test".into(), Some(true))],
        dns: Some(Default::default()),
        domains: vec![(ZONE.into(), true)],
        mail: Some(true),
        release: Some(true),
        ..ZoneState::default()
    };
    for (step, status) in names(&done) {
        let later = matches!(step.as_str(), "final_copy" | "cleanup");
        assert_eq!(status == "done", !later, "{step}");
    }
}
