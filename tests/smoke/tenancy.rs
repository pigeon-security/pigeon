use pigeon_capabilities::instances::{
    plan::{self, Ledger, Observed, SeenDomain, Step},
    record::Instance,
};
use serde_json::json;

fn tenant(id: &str, account: &str, worker: &str, bucket: &str, hostname: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": account},
        "zones": ["shared.example"],
        "repo": {"kind": "github", "full_name": format!("fixture/{id}")},
        "site": {"publishing": {"state": "enabled", "site": "public"}},
        "worker": worker,
        "sites": [
            {"name": "public", "bucket": bucket, "targets": [{"kind": "domain", "hostname": hostname}]}
        ],
        "version": 1
    })).unwrap()
}

fn empty_account(account: &str, hostname: &str) -> Observed {
    Observed {
        account_id: account.into(),
        bucket_exists: false,
        mount_buckets: Vec::new(),
        applied_mounts: Vec::new(),
        worker_exists: false,
        workers_dev: None,
        account_subdomain: None,
        domains: vec![SeenDomain {
            hostname: hostname.into(),
            zone_id: Some("approved-zone".into()),
            service: None,
        }],
        subdomains: Vec::new(),
    }
}

#[test]
fn shared_sites_planner_does_not_adopt_an_unowned_sibling_resource() {
    let account = "a".repeat(32);
    let requested = tenant("a", &account, "worker-a", "bucket-a", "a.shared.example");
    let mut seen = empty_account(&account, "a.shared.example");
    let ledger = Ledger::default();

    let clean = plan::plan(&requested, &seen, &ledger, None);
    assert!(clean.iter().all(|step| !step.stops()));
    assert!(clean.iter().any(|step| matches!(step,
        Step::AttachDomain { worker, hostname, .. }
        if worker == "worker-a" && hostname == "a.shared.example")));
    let approved = plan::digest(&requested, &account, &clean);

    seen.bucket_exists = true;
    seen.worker_exists = true;
    seen.domains[0].service = Some("worker-b".into());
    let observed = plan::plan(&requested, &seen, &ledger, None);
    // A wider credential does not establish ownership. Provider names that
    // appear after approval invalidate the plan and are never adopted.
    assert!(observed.iter().any(Step::stops));
    assert_ne!(plan::digest(&requested, &account, &observed), approved);
    assert!(observed.iter().all(|step| !matches!(
        step,
        Step::AttachDomain { .. } | Step::UploadWorker { .. } | Step::CreateBucket { .. }
    )));
}

fn shared(record: Instance) -> Instance {
    let mut value = serde_json::to_value(record).unwrap();
    value["shared_sites"] = json!(true);
    serde_json::from_value(value).unwrap()
}

fn initial_plan(record: &Instance, account: &str, hostname: &str) -> Vec<Step> {
    plan::plan(
        record,
        &empty_account(account, hostname),
        &Ledger::default(),
        None,
    )
}

#[test]
fn shared_sites_inventory_claims_are_exact_and_account_bound() {
    use pigeon_capabilities::instances::tenancy::Group;

    let account = "a".repeat(32);
    let north = shared(tenant(
        "north",
        &account,
        "node-north",
        "site-north",
        "north.shared.example",
    ));
    let south = shared(tenant(
        "south",
        &account,
        "node-south",
        "site-south",
        "south.shared.example",
    ));
    let mut inventory = Group::new(account.clone());
    let revision = inventory.revision;
    inventory.admit(&north.id, revision).unwrap();
    // Two administrators seeing the same revision cannot both update the group.
    assert!(inventory.admit(&south.id, revision).is_err());
    inventory.admit(&south.id, inventory.revision).unwrap();

    let steps = initial_plan(&north, &account, "north.shared.example");
    let proof = inventory.prepare(&north, &steps).unwrap();
    let resources: Vec<&str> = proof
        .resources
        .iter()
        .map(|resource| resource.id.as_str())
        .collect();
    assert!(resources.contains(&"node-north"));
    assert!(resources.contains(&"site-north"));
    assert!(resources.contains(&"north.shared.example"));

    let foreign = shared(tenant(
        "north",
        &"b".repeat(32),
        "node-north",
        "site-north",
        "north.shared.example",
    ));
    assert!(inventory.prepare(&foreign, &steps).is_err());

    // A crafted provider operation cannot gain authority just because the user
    // has a separate OAuth link to the same account.
    let mut grafted = steps.clone();
    grafted.push(Step::AttachDomain {
        hostname: "south.shared.example".into(),
        zone_id: "approved-zone".into(),
        worker: "node-south".into(),
    });
    assert!(inventory.prepare(&north, &grafted).is_err());
    let mut non_sites = steps.clone();
    non_sites.push(Step::CreateDatabase {
        name: "sibling-data".into(),
    });
    assert!(inventory.prepare(&north, &non_sites).is_err());
    let dedicated = tenant(
        "north",
        &account,
        "node-north",
        "site-north",
        "north.shared.example",
    );
    assert!(inventory.prepare(&dedicated, &steps).is_err());

    inventory.reserve(&north, &proof, "north-apply").unwrap();
    assert!(inventory.finish("north-apply"));
    let south_steps = initial_plan(&south, &account, "south.shared.example");
    let legitimate = inventory.prepare(&south, &south_steps).unwrap();

    let mut expanded = legitimate.clone();
    expanded.resources.push(proof.resources[0].clone());
    assert!(
        inventory
            .reserve(&south, &expanded, "expanded-apply")
            .is_err()
    );

    // Any of the three account-relative identities is enough to block the
    // sibling, including a claimed resource the provider no longer lists.
    for (worker, bucket, hostname) in [
        ("node-north", "site-south", "south.shared.example"),
        ("node-south", "site-north", "south.shared.example"),
        ("node-south", "site-south", "north.shared.example"),
    ] {
        let sibling = shared(tenant("south", &account, worker, bucket, hostname));
        assert!(
            inventory
                .prepare(&sibling, &initial_plan(&sibling, &account, hostname))
                .is_err()
        );
    }
    // Both instances can still use the same logical site name; it is the
    // provider resource footprint that must be disjoint.
    assert_eq!(north.sites[0].name, south.sites[0].name);
    inventory
        .reserve(&south, &legitimate, "south-apply")
        .unwrap();
    assert!(inventory.finish("south-apply"));
}

#[test]
fn shared_sites_two_reviewed_applies_cannot_race_or_replay() {
    use pigeon_capabilities::instances::tenancy::Group;

    let account = "c".repeat(32);
    let north = shared(tenant(
        "north",
        &account,
        "node-north",
        "site-north",
        "north.shared.example",
    ));
    let south = shared(tenant(
        "south",
        &account,
        "node-south",
        "site-south",
        "south.shared.example",
    ));
    let mut inventory = Group::new(account.clone());
    inventory.admit(&north.id, inventory.revision).unwrap();
    inventory.admit(&south.id, inventory.revision).unwrap();

    let north_steps = initial_plan(&north, &account, "north.shared.example");
    let south_steps = initial_plan(&south, &account, "south.shared.example");
    let north_review = inventory.prepare(&north, &north_steps).unwrap();
    let south_review = inventory.prepare(&south, &south_steps).unwrap();

    let mut stale_record = north.clone();
    stale_record.version += 1;
    let original_revision = inventory.revision;
    assert!(
        inventory
            .reserve(&stale_record, &north_review, "wrong-record")
            .is_err()
    );
    assert_eq!(inventory.revision, original_revision);

    inventory
        .reserve(&north, &north_review, "north-winner")
        .unwrap();
    let after_reserve = inventory.revision;
    assert!(
        inventory
            .reserve(&south, &south_review, "south-loser")
            .is_err()
    );
    assert!(
        inventory
            .reserve(&north, &north_review, "north-replay")
            .is_err()
    );
    assert!(!inventory.finish("south-loser"));
    assert_eq!(inventory.revision, after_reserve);
    assert!(inventory.finish("north-winner"));
    assert!(!inventory.finish("north-winner"));

    assert!(
        inventory
            .reserve(&south, &south_review, "south-stale")
            .is_err()
    );
    let refreshed = inventory.prepare(&south, &south_steps).unwrap();
    inventory
        .reserve(&south, &refreshed, "south-fresh")
        .unwrap();
    assert!(!inventory.finish("north-winner"));
    assert!(inventory.finish("south-fresh"));
}

#[test]
fn shared_sites_provider_inventory_requires_confirmed_ownership_and_exact_attachment_ids() {
    use pigeon_capabilities::instances::tenancy::Group;

    let account = "d".repeat(32);
    let hostname = "north.shared.example";
    let sibling = "south.shared.example";
    let north = shared(tenant(
        "north",
        &account,
        "node-north",
        "site-north",
        hostname,
    ));
    let south = shared(tenant(
        "south",
        &account,
        "node-south",
        "site-south",
        sibling,
    ));
    let mut group = Group::new(account.clone());
    group.admit(&north.id, group.revision).unwrap();
    group.admit(&south.id, group.revision).unwrap();

    let mut seen = empty_account(&account, hostname);
    group
        .verify_observed(&north, &Ledger::default(), &seen, &[])
        .unwrap();
    let proof = group
        .prepare(&north, &initial_plan(&north, &account, hostname))
        .unwrap();
    group.reserve(&north, &proof, "north-apply").unwrap();

    seen.bucket_exists = true;
    seen.worker_exists = true;
    seen.domains[0].service = Some("node-north".into());
    let observed = |id: Option<&str>| vec![(hostname.to_owned(), id.map(String::from))];
    // A reservation alone cannot adopt resources reported by the provider.
    assert!(
        group
            .verify_observed(
                &north,
                &Ledger::default(),
                &seen,
                &observed(Some("attachment-1"))
            )
            .is_err()
    );
    let ledger = Ledger {
        workers: vec![("node-north".into(), "uploaded-digest".into())],
        buckets: vec!["site-north".into()],
        domains: vec![hostname.into()],
        ..Ledger::default()
    };
    // Even the exact hostname, expected Worker, and ledger need the recorded provider ID.
    assert!(
        group
            .verify_observed(&north, &ledger, &seen, &observed(Some("attachment-1")))
            .is_err()
    );
    assert!(!group.record_domain(&north.id, "stale-token", hostname, "attachment-1"));
    assert!(!group.record_domain(&north.id, "north-apply", sibling, "attachment-1"));
    assert!(group.record_domain(&north.id, "north-apply", hostname, "attachment-1"));
    assert!(!group.record_domain(&north.id, "north-apply", hostname, "attachment-2"));
    assert!(group.finish("north-apply"));

    group
        .verify_observed(&north, &ledger, &seen, &observed(Some("attachment-1")))
        .unwrap();
    assert!(
        group
            .verify_observed(&north, &ledger, &seen, &observed(None))
            .is_err()
    );
    assert!(
        group
            .verify_observed(&north, &ledger, &seen, &observed(Some("attachment-2")))
            .is_err()
    );
    let proof = group
        .prepare(&south, &initial_plan(&south, &account, sibling))
        .unwrap();
    group.reserve(&south, &proof, "south-apply").unwrap();
    assert!(!group.record_domain(&south.id, "south-apply", sibling, "attachment-1"));
    assert!(group.record_domain(&south.id, "south-apply", sibling, "attachment-2"));
}

#[test]
fn shared_sites_admission_requires_the_exact_accepted_provider_administrator() {
    use pigeon_capabilities::instances::tenancy::provider_admin;
    use serde_json::json;

    let admin = json!({"account":{"id":"tenant-account"},"status":"accepted",
        "roles":["Super Administrator - All Privileges"]});
    assert!(provider_admin(&json!([admin.clone()]), "tenant-account"));
    assert!(!provider_admin(&json!([admin.clone()]), "sibling-account"));
    let mut pending = admin.clone();
    pending["status"] = json!("pending");
    assert!(!provider_admin(&json!([pending]), "tenant-account"));
    let mut editor = admin;
    editor["roles"] = json!(["Workers Administrator"]);
    assert!(!provider_admin(&json!([editor]), "tenant-account"));
}

#[test]
fn staged_sites_preserve_existing_data_and_jobs_ownership() {
    use pigeon_capabilities::instances::tenancy::{Group, Kind, Resource};

    let account = "f".repeat(32);
    let mut value = serde_json::to_value(tenant(
        "person-a",
        &account,
        "person-a",
        "person-a-site",
        "person-a.shared.example",
    ))
    .unwrap();
    value["data"] = json!({"placement":"own_worker", "multipart_mint":true});
    value["jobs"] = json!({"audit_bucket":"person-a-private-audit"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let fingerprint = "a".repeat(64);
    let slot = pigeon_capabilities::instances::data_publisher::slot_for("person-a", &fingerprint);
    let native = "1".repeat(32);
    let owned = Ledger {
        workers: vec![
            ("person-a".into(), "site-digest".into()),
            ("person-a-data".into(), "data-digest".into()),
        ],
        buckets: vec!["person-a-site".into(), "person-a-data".into()],
        databases: vec!["person-a-data".into()],
        domains: vec!["person-a.shared.example".into()],
        multipart: Some(pigeon_capabilities::instances::data_mint::Minted {
            token: native.clone(),
            name: "existing-token".into(),
            bucket: "person-a-data".into(),
            slot: slot.clone(),
            fingerprint,
            minted_ms: 1,
            expires_ms: 2,
        }),
        ..Ledger::default()
    };
    assert!(Group::with_incumbent(&incumbent, &Ledger::default(), None).is_err());
    let mut group = Group::with_incumbent(&incumbent, &owned, None).unwrap();
    let audit = Resource {
        kind: Kind::Bucket,
        id: "person-a-private-audit".into(),
    };
    assert_eq!(group.owner(&audit).unwrap().owner, "person-a");
    let incoming = [
        Resource {
            kind: Kind::Worker,
            id: "source-stage".into(),
        },
        Resource {
            kind: Kind::Bucket,
            id: "source-stage-site".into(),
        },
    ];
    assert!(
        group
            .reserve_stage("sibling", "source", &incoming, 0, "claim")
            .is_err()
    );
    assert!(
        group
            .reserve_stage(
                "person-a",
                "source",
                &[incoming[0].clone(), audit],
                0,
                "claim"
            )
            .is_err()
    );
    group
        .reserve_stage("person-a", "source", &incoming, 0, "claim")
        .unwrap();
    assert!(!group.members.contains("source"));
    assert!(group.prepare(&incumbent, &[]).is_err());
    assert!(group.finish("claim"));
    let maintenance = Step::Migrate {
        database: "person-a-data".into(),
        migrations: vec!["0009-existing".into()],
    };
    assert!(group.prepare(&incumbent, &[maintenance]).is_ok());
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::EnableWorkersDev {
                    name: "source-stage".into()
                }]
            )
            .is_err()
    );
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::CreateBucket {
                    name: "person-a-new".into(),
                    jurisdiction: None,
                    protected: true,
                }]
            )
            .is_err()
    );
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::SetMultipartLifecycle {
                    bucket: "person-a-private-audit".into()
                }]
            )
            .is_err()
    );

    let mut unready = owned.clone();
    unready.multipart = None;
    assert!(Group::with_incumbent(&incumbent, &unready, None).is_err());
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::MintPublisherToken {
                    bucket: "person-a-data".into(),
                    store: native.clone(),
                }]
            )
            .is_ok()
    );
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::MintPublisherToken {
                    bucket: "source-stage-site".into(),
                    store: native.clone(),
                }]
            )
            .is_err()
    );
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::RemovePublisherSlot {
                    store: native.clone(),
                    id: native.clone(),
                    slot,
                }]
            )
            .is_ok()
    );
    assert!(
        group
            .prepare(
                &incumbent,
                &[Step::RemovePublisherSlot {
                    store: native.clone(),
                    id: native,
                    slot: "SIBLING_SLOT".into(),
                }]
            )
            .is_err()
    );

    let mut changed = incumbent.clone();
    changed.version += 1;
    assert!(group.prepare(&changed, &[]).is_err());
    let staged = shared(tenant(
        "source",
        &account,
        "source-stage",
        "source-stage-site",
        "incoming.shared.example",
    ));
    assert!(group.prepare(&staged, &[]).is_err());
}

#[test]
fn staged_sites_pin_existing_container_binding_without_allowing_reprovision() {
    use pigeon_capabilities::instances::{
        data_ingest_runtime::{self, Ownership},
        tenancy::Group,
    };
    use pigeon_ingest::container_job::Runtime;

    let account = "a".repeat(32);
    let mut record = serde_json::to_value(tenant(
        "person-a",
        &account,
        "person-a",
        "person-a-site",
        "person-a.shared.example",
    ))
    .unwrap();
    let runtime = Runtime {
        image: format!(
            "registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:{}",
            "b".repeat(64)
        ),
        revision: "c".repeat(40),
    };
    record["data"] = json!({
        "placement":"own_worker",
        "ingest": {"connections":{"archive":{
            "provider":"backblaze","name":"archive","region":"ca-east-006",
            "bucket":"existing-archive","runtime":runtime
        }}}
    });
    let record: Instance = serde_json::from_value(record).unwrap();
    assert_eq!(data_ingest_runtime::configured(&record), Some(&runtime));
    let ledger = Ledger {
        workers: vec![
            ("person-a".into(), "site".into()),
            ("person-a-data".into(), "data".into()),
        ],
        buckets: vec!["person-a-site".into(), "person-a-data".into()],
        databases: vec!["person-a-data".into()],
        domains: vec!["person-a.shared.example".into()],
        ..Ledger::default()
    };
    let owner = Ownership {
        worker: "person-a-data".into(),
        namespace: "4".repeat(32),
        application: "person-a-data-ingest".into(),
        runtime: runtime.clone(),
    };
    let mut settings = json!({"bindings":[
        {"name":"INGEST_JOB","type":"durable_object_namespace","namespace_id":owner.namespace},
        {"name":"INGEST_IMAGE_REVISION","type":"plain_text","text":runtime.revision}
    ]});
    assert!(data_ingest_runtime::settings_match(
        &settings,
        &owner.namespace,
        &runtime
    ));
    assert!(!data_ingest_runtime::settings_match(
        &settings,
        &"5".repeat(32),
        &runtime
    ));
    settings["bindings"][1]["text"] = json!("d".repeat(40));
    assert!(!data_ingest_runtime::settings_match(
        &settings,
        &owner.namespace,
        &runtime
    ));

    assert!(Group::with_incumbent(&record, &ledger, None).is_err());
    let mut foreign = owner.clone();
    foreign.worker = "sibling-data".into();
    assert!(Group::with_incumbent(&record, &ledger, Some(foreign)).is_err());
    let mut changed = owner.clone();
    changed.runtime.revision = "a".repeat(40);
    assert!(Group::with_incumbent(&record, &ledger, Some(changed)).is_err());
    let group = Group::with_incumbent(&record, &ledger, Some(owner.clone())).unwrap();
    assert_eq!(
        group.incumbent.as_ref().unwrap().runtime.as_ref(),
        Some(&owner)
    );
    assert!(
        group
            .prepare(
                &record,
                &[Step::Migrate {
                    database: "person-a-data".into(),
                    migrations: vec!["maintenance".into()]
                }]
            )
            .is_ok()
    );
    let upload = |runtime| {
        serde_json::from_value(json!({
            "step":"upload_data_worker", "name":"person-a-data", "artifact":"a",
            "bucket":"person-a-data", "database":"person-a-data", "module":"b",
            "replaces":true, "ingest_runtime":runtime
        }))
        .unwrap()
    };
    assert!(group.prepare(&record, &[upload(Some(runtime))]).is_err());
    assert!(group.prepare(&record, &[upload(None)]).is_err());
}

#[test]
fn converted_account_keeps_incumbent_zones_and_allows_a_distinct_sites_tenant() {
    use pigeon_capabilities::instances::tenancy::{Adoption, Group, Kind, Resource};

    let account = "a".repeat(32);
    let incumbent = tenant(
        "owner",
        &account,
        "owner-app",
        "owner-files",
        "owner.example",
    );
    let ledger = Ledger {
        workers: vec![("owner-app".into(), "current".into())],
        buckets: vec!["owner-files".into()],
        domains: vec!["owner.example".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&incumbent, &ledger, None).unwrap();
    assert!(!group.accepts_incumbent_sibling(&incumbent));
    let adopted = group.incumbent.as_mut().unwrap();
    adopted.adoption = Some(Adoption {
        linked_ms: 123,
        ledger_digest: "reviewed ledger".into(),
        evidence_digest: "reviewed provider evidence".into(),
        converted_ms: 456,
    });
    adopted.zones.insert("owner-zone".into());
    group
        .claims
        .iter_mut()
        .find(|claim| claim.resource.kind == Kind::Domain)
        .unwrap()
        .provider_id = Some("original-domain-id".into());

    assert!(group.accepts_incumbent_sibling(&incumbent));
    assert!(!group.accepts_incumbent_sibling(&shared(incumbent.clone())));
    let mut later = incumbent.clone();
    later.version += 1;
    assert!(!group.accepts_incumbent_sibling(&later));

    let incoming = shared(tenant(
        "entrant",
        &account,
        "entrant-app",
        "entrant-files",
        "entrant.example",
    ));
    group.admit(&incoming.id, group.revision).unwrap();
    let attach = |zone_id: &str| Step::AttachDomain {
        hostname: "entrant.example".into(),
        zone_id: zone_id.into(),
        worker: "entrant-app".into(),
    };
    assert!(group.prepare(&incoming, &[attach("entrant-zone")]).is_ok());
    assert!(group.prepare(&incoming, &[attach("owner-zone")]).is_err());

    let record_claim = group
        .owner(&Resource {
            kind: Kind::Domain,
            id: "owner.example".into(),
        })
        .unwrap();
    assert_eq!(record_claim.owner, "owner");
    assert_eq!(
        record_claim.provider_id.as_deref(),
        Some("original-domain-id")
    );
    let mut seen = empty_account(&account, "owner.example");
    seen.worker_exists = true;
    seen.bucket_exists = true;
    assert!(
        group
            .verify_observed(
                &incumbent,
                &ledger,
                &seen,
                &[("owner.example".into(), Some("original-domain-id".into()))]
            )
            .is_ok()
    );
    assert!(
        group
            .verify_observed(
                &incumbent,
                &ledger,
                &seen,
                &[("owner.example".into(), Some("replaced-domain-id".into()))]
            )
            .is_err()
    );
}

#[test]
fn shared_sites_conversion_passkey_binds_account_ledger_link_and_provider_evidence() {
    use pigeon_capabilities::console::write::{Policy, action, digest};

    let action = action("shared-sites-convert").unwrap();
    assert_eq!(action.policy, Policy::Passkey);
    let valid = json!({
        "instance":"owner", "account":"a".repeat(32), "version":5, "linked_ms":17,
        "ledger_digest":"l".repeat(43), "evidence_digest":"e".repeat(43)
    });
    let blank = json!(null);
    let target = action.target(&valid).unwrap();
    let original = digest(action, "admin", &target, &blank, None);
    assert!(
        action
            .summary(&target, &blank)
            .target
            .contains(&"a".repeat(32))
    );
    for (field, value) in [
        ("account", json!("b".repeat(32))),
        ("version", json!(6)),
        ("linked_ms", json!(18)),
        ("ledger_digest", json!("m".repeat(43))),
        ("evidence_digest", json!("f".repeat(43))),
    ] {
        let mut drift = target.clone();
        drift[field] = value;
        assert_ne!(
            original,
            digest(
                action,
                "admin",
                &action.target(&drift).unwrap(),
                &blank,
                None
            )
        );
    }
    let mut malformed = target;
    malformed["provider_credentials"] = json!("unexpected");
    assert!(action.target(&malformed).is_err());
}

#[test]
fn incumbent_rereview_advances_only_the_exact_owned_inventory() {
    use pigeon_capabilities::instances::tenancy::{
        Claim, Group, IncumbentReview, Kind, Resource, evidence::Evidence,
    };

    let account = "a".repeat(32);
    let current = tenant(
        "owner",
        &account,
        "owner-app",
        "owner-files",
        "owner.shared.example",
    );
    let ledger = Ledger {
        workers: vec![("owner-app".into(), "current".into())],
        buckets: vec!["owner-files".into()],
        domains: vec!["owner.shared.example".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&current, &ledger, None).unwrap();
    let old_proof = group.prepare(&current, &[]).unwrap();
    let mut next = current.clone();
    next.version += 1;
    next.zones.push("new.example".into());
    assert!(group.incumbent_edit(&current, &next).is_ok());
    assert!(
        group
            .incumbent_edit(&current, &shared(next.clone()))
            .is_err()
    );
    let moved = tenant(
        "owner",
        &"b".repeat(32),
        "owner-app",
        "owner-files",
        "owner.shared.example",
    );
    assert!(group.incumbent_edit(&current, &moved).is_err());
    assert!(group.prepare(&next, &[]).unwrap_err().contains("re-review"));

    let stamp = IncumbentReview {
        linked_ms: 17,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 18,
    };
    let zone = |name, id| {
        json!({
            "name":name, "zone_id":id, "worker_routes_digest":"routes",
            "email_routing_enabled":false, "email_routing_digest":"mail", "email_mx_digest":null,
        })
    };
    let evidence: Evidence = serde_json::from_value(json!({
        "workers":[], "buckets":[],
        "domains":[{"hostname":"owner.shared.example","provider_id":"owned-domain","zone_id":"owned-zone"}],
        "zones":[zone("shared.example", "owned-zone"), zone("new.example", "new-zone")],
        "databases":[], "queues":[], "email_destinations_digest":null
    })).unwrap();
    assert!(
        group
            .clone()
            .rereview(&next, &evidence, group.revision + 1, stamp.clone())
            .is_err()
    );
    let sibling = Claim {
        resource: Resource {
            kind: Kind::Domain,
            id: "app.new.example".into(),
        },
        owner: "sibling".into(),
        provider_id: Some("sibling-domain".into()),
    };
    group.claims.push(sibling);
    assert!(
        group
            .clone()
            .rereview(&next, &evidence, group.revision, stamp.clone())
            .unwrap_err()
            .contains("owned by sibling")
    );
    group.claims.pop();
    let mut busy = group.clone();
    busy.reserve(&current, &old_proof, "active").unwrap();
    assert!(busy.incumbent_edit(&current, &next).is_err());
    assert!(
        busy.clone()
            .rereview(&next, &evidence, busy.revision, stamp.clone())
            .is_err()
    );

    let mut fresh = group
        .clone()
        .rereview(&next, &evidence, group.revision, stamp.clone())
        .unwrap();
    assert_eq!(fresh.revision, group.revision + 1);
    let owner = fresh.incumbent.as_ref().unwrap();
    assert_eq!(owner.review, Some(stamp.clone()));
    assert_eq!(owner.record_version, next.version);
    assert!(owner.zones.contains("new-zone"));
    assert!(fresh.reserve(&current, &old_proof, "stale").is_err());
    let proof = fresh.prepare(&next, &[]).unwrap();
    assert!(fresh.reserve(&next, &proof, "reviewed").is_ok());
    assert!(fresh.finish("reviewed"));

    let mut third = next;
    third.version += 1;
    let mut drifted = evidence;
    drifted.domains[0].provider_id = "changed".into();
    assert!(
        fresh
            .clone()
            .rereview(&third, &drifted, fresh.revision, stamp)
            .unwrap_err()
            .contains("changed its provider identity")
    );
    assert!(
        fresh
            .prepare(&third, &[])
            .unwrap_err()
            .contains("re-review")
    );
}

#[test]
fn incumbent_rereview_passkey_binds_current_revision_and_provider_evidence() {
    use pigeon_capabilities::{
        console::write::{Policy, action, digest},
        membership::{Need, Role, write_need},
    };

    let review = action("shared-sites-incumbent-review").unwrap();
    assert_eq!(review.policy, Policy::Passkey);
    let target = review
        .target(&json!({
            "revision":7,
            "ownership":{
                "instance":"owner", "account":"a".repeat(32), "version":5, "linked_ms":17,
                "ledger_digest":"l".repeat(43), "evidence_digest":"e".repeat(43),
            }
        }))
        .unwrap();
    assert_eq!(
        write_need(review, &target),
        Need::On(Some("owner".into()), Role::Owner)
    );
    let original = digest(review, "owner", &target, &json!(null), None);
    let mut stale = target.clone();
    stale["revision"] = json!(8);
    assert_ne!(
        original,
        digest(review, "owner", &stale, &json!(null), None)
    );
    let mut drifted = target;
    drifted["ownership"]["evidence_digest"] = json!("f".repeat(43));
    assert_ne!(
        original,
        digest(review, "owner", &drifted, &json!(null), None)
    );
    drifted["provider_credentials"] = json!("unexpected");
    assert!(review.target(&drifted).is_err());
}

fn data_tenant(account: &str, data: serde_json::Value) -> Instance {
    let mut value = json!({
        "id": "tenant-a",
        "title": "tenant-a",
        "account": {"kind": "linked", "account_id": account},
        "shared_sites": true,
        "data": data,
        "instance": {"mcp-federation": {"federation": [{
            "peer": "pigeon.dev", "person": "p-7f3a2c", "all_apps": true,
            "tools": ["digitalocean_droplet_status"]}]}},
        "version": 1
    });
    if value["data"].is_null() {
        value.as_object_mut().unwrap().remove("data");
    }
    serde_json::from_value(value).unwrap()
}

fn data_step(json: serde_json::Value) -> Step {
    serde_json::from_value(json).unwrap()
}

/// A shared account tenant may be Data only (docs/plans/shared-data-tenants.md): its store in
/// its own Worker with its bucket and D1, plus MCP Federation, no site and no instance Worker.
/// Its reservation covers exactly those three names, and only their writes pass, bound to them,
/// with nothing account-wide (backup, ingest runtime, publisher, compute registries). Inline
/// stores, backups and other capabilities stay outside a tenant's footprint.
#[test]
fn shared_account_admits_a_data_only_tenant_with_exact_claims() {
    use pigeon_capabilities::instances::tenancy::{Group, Kind, profile_problem, resources};

    let account = "a".repeat(32);
    let tenant_a = data_tenant(&account, json!({"placement": "own_worker"}));
    assert_eq!(profile_problem(&tenant_a), None);
    let reserved = resources(&tenant_a);
    let claimed: Vec<(Kind, &str)> = reserved.iter().map(|r| (r.kind, r.id.as_str())).collect();
    assert_eq!(
        claimed,
        vec![
            (Kind::Worker, "tenant-a-data"),
            (Kind::Bucket, "tenant-a-data"),
            (Kind::Database, "tenant-a-data"),
            (Kind::Database, "tenant-a-data-catalog"),
        ]
    );

    // A bare tenant, with nothing yet, is admissible too.
    let bare = data_tenant(&account, json!(null));
    assert_eq!(profile_problem(&bare), None);
    assert!(resources(&bare).is_empty());

    for (data, why) in [
        (json!({"placement": "inline"}), "own Worker"),
        (
            json!({"placement": "own_worker", "multipart_publisher": "a".repeat(64)}),
            "no hand-made multipart publisher",
        ),
        (
            json!({"placement": "own_worker", "addresses": [{"local": "x"}]}),
            "no hand-made multipart publisher",
        ),
    ] {
        let refused = profile_problem(&data_tenant(&account, data)).unwrap();
        assert!(refused.contains(why), "{refused}");
    }
    let mut named = tenant_a.clone();
    named.worker = Some("tenant-a".into());
    assert!(
        profile_problem(&named)
            .unwrap()
            .contains("Worker and sites")
    );

    let mut inventory = Group::new(account.clone());
    inventory.admit("tenant-a", inventory.revision).unwrap();
    let upload = json!({"step": "upload_data_worker", "name": "tenant-a-data",
        "artifact": "a", "bucket": "tenant-a-data", "database": "tenant-a-data", "catalog": "tenant-a-data-catalog",
        "module": "m", "replaces": false});
    let steps = vec![
        data_step(json!({"step": "create_bucket", "name": "tenant-a-data", "jurisdiction": null})),
        data_step(json!({"step": "create_database", "name": "tenant-a-data"})),
        data_step(json!({"step": "migrate", "database": "tenant-a-data", "migrations": ["0001"]})),
        data_step(json!({"step": "create_database", "name": "tenant-a-data-catalog"})),
        data_step(
            json!({"step": "migrate", "database": "tenant-a-data-catalog", "migrations": ["0008"]}),
        ),
        data_step(upload.clone()),
        data_step(json!({"step": "enable_workers_dev", "name": "tenant-a-data"})),
    ];
    let proof = inventory.prepare(&tenant_a, &steps).unwrap();
    assert_eq!(proof.resources.len(), 4);

    // Writes outside the claims, or binding anything account-wide, are refused.
    for step in [
        json!({"step": "create_database", "name": "incumbent-data"}),
        json!({"step": "migrate", "database": "other-data-catalog", "migrations": ["0008"]}),
        {
            let mut u = upload.clone();
            u["catalog"] = json!("other-data-catalog");
            u
        },
        json!({"step": "upload_data_worker", "name": "tenant-a-data", "artifact": "a",
               "bucket": "incumbent-data", "database": "tenant-a-data", "module": "m", "replaces": false}),
        {
            let mut u = upload.clone();
            u["backup"] = json!("tenant-a-backup");
            u
        },
        {
            let mut u = upload.clone();
            u["mail_import"] = json!(true);
            u
        },
        json!({"step": "create_queue", "name": "tenant-a-data-backup"}),
        json!({"step": "create_secrets_store", "name": "default_secrets_store"}),
    ] {
        assert!(
            inventory
                .prepare(&tenant_a, &[data_step(step.clone())])
                .is_err(),
            "{step}"
        );
    }

    // A sibling already holding a name keeps it.
    let mut taken = Group::new(account.clone());
    taken.admit("tenant-a", taken.revision).unwrap();
    let other = data_tenant(&account, json!({"placement": "own_worker"}));
    let mut other: serde_json::Value = serde_json::to_value(other).unwrap();
    other["id"] = json!("other");
    let other: Instance = serde_json::from_value(other).unwrap();
    taken.admit("other", taken.revision).unwrap();
    let reviewed = taken.prepare(&other, &[]).unwrap();
    taken.reserve(&other, &reviewed, "token").unwrap();
    assert!(
        resources(&other)
            .iter()
            .all(|r| taken.owner(r).is_some_and(|c| c.owner == "other"))
    );
    assert!(
        resources(&other)
            .iter()
            .all(|r| !resources(&tenant_a).contains(r))
    );
}

const MAIL_ZONE: &str = "example.test";
const MAIL_ZONE_ID: &str = "1234567890abcdef1234567890abcdef";
const MAIL_DOMAIN: &str = "tenant-a.example.test";
const MAIL_ADDRESS: &str = "backblaze@tenant-a.example.test";
const MAIL_WORKER: &str = "tenant-a-data";

fn mail_tenant(id: &str, domain: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": "a".repeat(32)},
        "shared_sites": true,
        "zones": [MAIL_ZONE],
        "data": {
            "placement": "own_worker",
            "email": {"domain": domain, "addresses": [{"local": "backblaze"}]}
        }
    }))
    .unwrap()
}

#[test]
fn core_data_only_tenant_mail_claims_only_an_available_subdomain() {
    use pigeon_capabilities::instances::{
        record::{Rules, validate},
        tenancy::Group,
    };

    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &["platform".into()],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    let tenant_a = mail_tenant("tenant-a", MAIL_DOMAIN);
    assert_eq!(validate(&tenant_a, &[], &rules), Vec::<String>::new());

    // An explicit apex, the implicit first-zone apex, and a deceptive zone suffix all fail.
    for refused in [
        mail_tenant("tenant-a", MAIL_ZONE),
        {
            let mut implicit = tenant_a.clone();
            implicit
                .capabilities
                .get_mut(pigeon_capabilities::email::NAME)
                .unwrap()
                .domain = None;
            implicit
        },
        mail_tenant("tenant-a", "tenant-a.notexample.test"),
    ] {
        assert!(!validate(&refused, &[], &rules).is_empty(), "{refused:?}");
    }
    let mut reserved = mail_tenant("tenant-a", "platform.pigeon.dev");
    reserved.zones = vec!["pigeon.dev".into()];
    let problems = validate(&reserved, &[], &rules).join("\n");
    assert!(problems.contains("platform.pigeon.dev"), "{problems}");

    let sibling = mail_tenant("sibling", MAIL_DOMAIN);
    assert_eq!(validate(&sibling, &[], &rules), Vec::<String>::new());
    assert!(!validate(&tenant_a, std::slice::from_ref(&sibling), &rules).is_empty());

    // A stale record must not get past the account's reservation either.
    let mut group = Group::new("a".repeat(32));
    group.admit("sibling", group.revision).unwrap();
    group.admit("tenant-a", group.revision).unwrap();
    let reviewed = group.prepare(&sibling, &[]).unwrap();
    group.reserve(&sibling, &reviewed, "fixture").unwrap();
    assert!(group.prepare(&tenant_a, &[]).is_err());
}

#[test]
fn core_tenant_mail_permits_only_the_declared_literal_rule() {
    use pigeon_capabilities::instances::tenancy::Group;

    let tenant_a = mail_tenant("tenant-a", MAIL_DOMAIN);
    let mut group = Group::new("a".repeat(32));
    group.admit("tenant-a", group.revision).unwrap();
    let rule = json!({"step": "create_email_rule", "zone": MAIL_ZONE, "zone_id": MAIL_ZONE_ID,
        "domain": MAIL_DOMAIN, "address": MAIL_ADDRESS, "worker": MAIL_WORKER});
    let literal = data_step(rule.clone());
    assert!(literal.changes());
    group.prepare(&tenant_a, &[literal]).unwrap();

    for (field, value) in [
        ("zone", "foreign.example"),
        ("domain", "sibling.example.test"),
        ("address", "backblaze@sibling.example.test"),
        ("address", "unlisted@tenant-a.example.test"),
        ("address", "*@tenant-a.example.test"),
        ("worker", "sibling-data"),
    ] {
        let mut changed = rule.clone();
        changed[field] = json!(value);
        assert!(
            group.prepare(&tenant_a, &[data_step(changed)]).is_err(),
            "{field}: {value}"
        );
    }
    group
        .prepare(
            &tenant_a,
            &[Step::WriteEmailConfig {
                database: MAIL_WORKER.into(),
                digest: pigeon_capabilities::email::config(&tenant_a)
                    .unwrap()
                    .digest(),
            }],
        )
        .unwrap();
    for step in [
        Step::WriteEmailConfig {
            database: "sibling-data".into(),
            digest: "fixture".into(),
        },
        Step::EnableEmailRouting {
            zone: MAIL_ZONE.into(),
            zone_id: MAIL_ZONE_ID.into(),
            adds: vec![],
        },
        Step::SetCatchAll {
            zone: MAIL_ZONE.into(),
            zone_id: MAIL_ZONE_ID.into(),
            worker: MAIL_WORKER.into(),
        },
        Step::RemoveStaleDns {
            zone_id: MAIL_ZONE_ID.into(),
            id: "existing".into(),
            name: MAIL_DOMAIN.into(),
            kind: "TXT".into(),
            content: "fixture".into(),
            why: "fixture".into(),
        },
    ] {
        assert!(
            group
                .prepare(&tenant_a, std::slice::from_ref(&step))
                .is_err(),
            "{step:?}"
        );
    }
}

#[test]
fn owned_tenant_apex_permits_exact_mail_and_keeps_other_restrictions() {
    use pigeon_capabilities::{
        email,
        instances::tenancy::{self, Group, TenantZone},
    };

    let mut record = mail_tenant("tenant-a", MAIL_ZONE);
    let mail = record.capabilities.get_mut(email::NAME).unwrap();
    mail.domain = None;
    mail.addresses.clear();
    mail.recipient_mailboxes = true;
    mail.forward =
        serde_json::from_value(json!({"to":"user@example.test","skip":["billing"]})).unwrap();

    let mut group = Group::new("a".repeat(32));
    group.admit("tenant-a", group.revision).unwrap();
    assert!(tenancy::profile_problem_in(&record, Some(&group)).is_some());
    group.tenant_zones.push(TenantZone {
        instance: record.id.clone(),
        zone: MAIL_ZONE.into(),
        zone_id: MAIL_ZONE_ID.into(),
    });
    assert!(tenancy::profile_problem_in(&record, Some(&group)).is_none());
    let mut ambiguous = record.clone();
    ambiguous.zones.push(MAIL_DOMAIN.into());
    assert!(tenancy::profile_problem_in(&ambiguous, Some(&group)).is_some());
    let config = email::config(&record).unwrap();
    assert!(config.recipient_mailboxes);
    assert_eq!(config.forward_skip, ["billing"]);

    let enable = Step::EnableEmailRouting {
        zone: MAIL_ZONE.into(),
        zone_id: MAIL_ZONE_ID.into(),
        adds: vec![],
    };
    let route = Step::SetCatchAll {
        zone: MAIL_ZONE.into(),
        zone_id: MAIL_ZONE_ID.into(),
        worker: MAIL_WORKER.into(),
    };
    let draft = Step::WriteEmailConfig {
        database: MAIL_WORKER.into(),
        digest: config.digest(),
    };
    group.prepare(&record, &[enable, route, draft]).unwrap();

    for step in [
        Step::SetCatchAll {
            zone: MAIL_ZONE.into(),
            zone_id: MAIL_ZONE_ID.into(),
            worker: "incumbent-a-data".into(),
        },
        Step::SetCatchAll {
            zone: MAIL_ZONE.into(),
            zone_id: "b".repeat(32),
            worker: MAIL_WORKER.into(),
        },
        Step::SetCatchAll {
            zone: MAIL_DOMAIN.into(),
            zone_id: MAIL_ZONE_ID.into(),
            worker: MAIL_WORKER.into(),
        },
        Step::AddDestination {
            email: "other@example.test".into(),
        },
        Step::CreateEmailRule {
            zone: MAIL_ZONE.into(),
            zone_id: MAIL_ZONE_ID.into(),
            worker: MAIL_WORKER.into(),
            domain: MAIL_ZONE.into(),
            address: "user@example.test".into(),
        },
        Step::RemoveStaleDns {
            zone_id: MAIL_ZONE_ID.into(),
            id: "existing".into(),
            name: MAIL_ZONE.into(),
            kind: "TXT".into(),
            content: "fixture".into(),
            why: "fixture".into(),
        },
    ] {
        assert!(
            group.prepare(&record, std::slice::from_ref(&step)).is_err(),
            "{step:?}"
        );
    }
}

#[test]
fn owned_tenant_apex_plan_blocks_foreign_mail_and_unmanaged_routes() {
    use pigeon_capabilities::instances::data_plan::{
        DnsRecord, SeenData, SeenEmailRule, data_steps,
    };

    let record = mail_tenant("tenant-a", MAIL_ZONE);
    let mut seen = SeenData {
        zone_id: Some(MAIL_ZONE_ID.into()),
        owned_apex_mail: true,
        email_rules: Some(Vec::new()),
        ..SeenData::default()
    };
    let ledger = Ledger::default();
    let steps = data_steps(&record, &seen, &ledger, None);
    assert!(steps.iter().any(
        |step| matches!(step, Step::EnableEmailRouting { zone_id, .. } if zone_id == MAIL_ZONE_ID)
    ));
    assert!(
        steps
            .iter()
            .any(|step| matches!(step, Step::SetCatchAll { worker, .. } if worker == MAIL_WORKER))
    );

    seen.dns.push(DnsRecord {
        id: "fixture".into(),
        name: MAIL_ZONE.into(),
        kind: "MX".into(),
        content: "mx.example.test".into(),
    });
    assert!(data_steps(&record, &seen, &ledger, None).iter().any(
        |step| matches!(step, Step::Blocked { why } if why.contains("non-Cloudflare apex MX"))
    ));
    seen.dns.clear();

    seen.email_rules = Some(vec![SeenEmailRule {
        id: "fixture".into(),
        address: "user@example.test".into(),
        enabled: true,
        worker: None,
    }]);
    assert!(
        data_steps(&record, &seen, &ledger, None)
            .iter()
            .any(|step| matches!(step, Step::Blocked { why } if why.contains("literal apex rule")))
    );
    seen.email_rules = Some(Vec::new());

    seen.catch_all = Some(MAIL_WORKER.into());
    assert!(
        data_steps(&record, &seen, &ledger, None)
            .iter()
            .any(|step| matches!(step, Step::Conflict { what, .. } if what == "catch-all"))
    );
}

#[test]
fn incumbent_review_without_zone_names_is_due_again_and_then_guards_tenant_mail() {
    use pigeon_capabilities::instances::tenancy::{Group, IncumbentReview, evidence::Evidence};

    let account = "a".repeat(32);
    let incumbent = tenant(
        "incumbent",
        &account,
        "incumbent-app",
        "incumbent-files",
        "incumbent.shared.example",
    );
    let ledger = Ledger {
        workers: vec![("incumbent-app".into(), "current".into())],
        buckets: vec!["incumbent-files".into()],
        domains: vec!["incumbent.shared.example".into()],
        ..Ledger::default()
    };
    let stamp = IncumbentReview {
        linked_ms: 17,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 18,
    };
    // A review stored at the current record version before zone names were recorded.
    let mut group = Group::with_incumbent(&incumbent, &ledger, None).unwrap();
    {
        let owner = group.incumbent.as_mut().unwrap();
        owner.review = Some(stamp.clone());
        owner.zones = ["owned-zone".to_string()].into();
        owner.zone_names.clear();
        assert!(!owner.reviewed_at(incumbent.version));
    }
    group.admit("tenant-a", group.revision).unwrap();
    let tenant_a = mail_tenant("tenant-a", MAIL_DOMAIN);
    assert!(
        group
            .prepare(&tenant_a, &[])
            .unwrap_err()
            .contains("zone names are not recorded")
    );

    // The re-review at the same record version records the names.
    let evidence: Evidence = serde_json::from_value(json!({
        "workers":[], "buckets":[],
        "domains":[{"hostname":"incumbent.shared.example","provider_id":"owned-domain","zone_id":"owned-zone"}],
        "zones":[{
            "name":"shared.example", "zone_id":"owned-zone", "worker_routes_digest":"routes",
            "email_routing_enabled":false, "email_routing_digest":"mail", "email_mx_digest":null,
        }],
        "databases":[], "queues":[], "email_destinations_digest":null
    }))
    .unwrap();
    let fresh = group
        .clone()
        .rereview(&incumbent, &evidence, group.revision, stamp.clone())
        .unwrap();
    let owner = fresh.incumbent.as_ref().unwrap();
    assert_eq!(owner.record_version, incumbent.version);
    assert!(owner.zone_names.contains("shared.example"));
    assert!(owner.reviewed_at(incumbent.version));
    assert!(
        fresh
            .clone()
            .rereview(&incumbent, &evidence, fresh.revision, stamp)
            .unwrap_err()
            .contains("already reviewed")
    );

    // A tenant mail hostname outside the incumbent's zones plans; one inside is still refused.
    fresh.prepare(&tenant_a, &[]).unwrap();
    let mut inside = mail_tenant("tenant-a", "tenant-a.shared.example");
    inside.zones = vec!["shared.example".into()];
    assert!(
        fresh
            .prepare(&inside, &[])
            .unwrap_err()
            .contains("reserved to incumbent")
    );
}

/// A shared account tenant with Jobs and DigitalOcean ingest (docs/plans/shared-tenant-ingest.md):
/// the Data store in its own Worker, a minted multipart publisher, one Spaces connection staged
/// in the account's Secrets Store, and DigitalOcean compute, all in `team`.
fn ingest_tenant(id: &str, account: &str, team: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": account},
        "shared_sites": true,
        "data": {
            "placement": "own_worker",
            "multipart_mint": true,
            "ingest": {
                "connections": {"spaces": {
                    "provider": "digitalocean", "region": "tor1", "bucket": "source-bucket",
                    "prefix": "canary/"}},
                "source_generations": {"spaces": "g".repeat(43)},
            },
        },
        "cloud": {
            "gateway": {"placement": "inline"},
            "digitalocean": {"team_id": team, "droplet_health": true,
                "spaces": {"region": "tor1", "bucket": "source-bucket"}},
        },
        "jobs": {"audit_bucket": format!("{id}-jobs-audit")},
        "instance": {"mcp-federation": {"federation": [{
            "peer": "pigeon.dev", "person": "p-7f3a2c", "all_apps": true,
            "tools": ["digitalocean_droplet_status", "digitalocean_droplet_jobs",
                      "digitalocean_droplet_job"]}]}},
        "version": 1
    }))
    .unwrap()
}

fn compute_slot(instance: &str, team: &str, generation: &str) -> String {
    pigeon_cloud::digitalocean_compute::Pin {
        team: team.into(),
        generation: generation.into(),
    }
    .binding(instance)
    .unwrap()
}

/// The incumbent of the converted account, with its own minted publisher and Jobs bucket.
fn ingest_incumbent(account: &str) -> (Instance, pigeon_capabilities::instances::tenancy::Group) {
    use pigeon_capabilities::instances::{data_mint::Minted, data_publisher, tenancy::Group};
    let mut value = serde_json::to_value(tenant(
        "incumbent",
        account,
        "incumbent",
        "incumbent-site",
        "incumbent.shared.example",
    ))
    .unwrap();
    value["data"] = json!({"placement": "own_worker", "multipart_mint": true});
    value["jobs"] = json!({"audit_bucket": "incumbent-jobs-audit"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let fingerprint = "b".repeat(64);
    let owned = Ledger {
        workers: vec![
            ("incumbent".into(), "site".into()),
            ("incumbent-data".into(), "data".into()),
        ],
        buckets: vec!["incumbent-site".into(), "incumbent-data".into()],
        databases: vec!["incumbent-data".into()],
        domains: vec!["incumbent.shared.example".into()],
        multipart: Some(Minted {
            token: "9".repeat(32),
            name: "incumbent-token".into(),
            bucket: "incumbent-data".into(),
            slot: data_publisher::slot_for("incumbent", &fingerprint),
            fingerprint,
            minted_ms: 1,
            expires_ms: 2,
        }),
        ..Ledger::default()
    };
    let group = Group::with_incumbent(&incumbent, &owned, None).unwrap();
    (incumbent, group)
}

/// What a tenant's ingest plan writes: the account's store, its Data Worker binding its own
/// publisher slot and compute generation, the lifecycle rule, a stale slot and the next mint.
fn ingest_steps(id: &str, account: &str, team: &str, store: &str) -> Vec<Step> {
    use pigeon_capabilities::instances::data_publisher;
    let data = format!("{id}-data");
    let current = data_publisher::slot_for(id, &"c".repeat(64));
    let stale = data_publisher::slot_for(id, &"d".repeat(64));
    vec![
        data_step(json!({"step": "create_secrets_store", "name": "pigeon"})),
        data_step(
            json!({"step": "upload_data_worker", "name": data, "artifact": "a",
            "bucket": data, "database": data, "module": "m", "replaces": true,
            "publisher": {"account": account, "bucket": data, "store": store, "slot": current,
                "generation": "1", "fingerprint": "c".repeat(64)},
            "digitalocean_compute": {"account": account, "store": store, "pins": [
                {"pin": {"team": team, "generation": "e".repeat(24)}, "fingerprint": "f"}]}}),
        ),
        data_step(json!({"step": "set_multipart_lifecycle", "bucket": data})),
        data_step(
            json!({"step": "remove_publisher_slot", "store": store, "id": "4".repeat(32),
            "slot": stale}),
        ),
        data_step(json!({"step": "mint_publisher_token", "bucket": data, "store": store})),
    ]
}

/// `value` with the field at JSON pointer `path` set (added when absent).
fn with_field(mut value: serde_json::Value, path: &str, field: serde_json::Value) -> Step {
    let (parent, key) = path.rsplit_once('/').unwrap();
    value.pointer_mut(parent).unwrap()[key] = field;
    data_step(value)
}

/// A shared account tenant may run Jobs and DigitalOcean ingest as an independent connection
/// (docs/plans/shared-tenant-ingest.md): its own audit bucket, its own Secrets Store slot
/// namespaces, its own minted token, even in the same DigitalOcean team as a sibling. The
/// account's one Secrets Store is shared, created once and never another's to delete.
#[test]
fn shared_tenant_ingest_claims_only_its_own_slots_token_and_buckets() {
    use pigeon_capabilities::ingest::connections;
    use pigeon_capabilities::instances::{
        data_publisher,
        tenancy::{Kind, Resource, SHARED, STORE, overlaps, profile_problem, resources},
    };

    let account = "4".repeat(32);
    let team = "team-shared_1";
    let store = "5".repeat(32);
    let tenant_a = ingest_tenant("tenant-a", &account, team);
    // The same DigitalOcean team, but a separate connection.
    let june = ingest_tenant("june", &account, team);
    assert_eq!(profile_problem(&tenant_a), None);
    assert_eq!(profile_problem(&june), None);
    // The whole record validates as a proposal would, beside its sibling.
    let rules = pigeon_capabilities::instances::record::Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    assert_eq!(
        pigeon_capabilities::instances::record::validate(
            &tenant_a,
            std::slice::from_ref(&june),
            &rules
        ),
        Vec::<String>::new()
    );

    let source = connections::owned_bindings(&tenant_a)
        .unwrap()
        .remove(0)
        .slot;
    let publisher = data_publisher::slot_prefix_for("tenant-a", None);
    let full = compute_slot("tenant-a", team, &"0".repeat(24));
    let compute = &full[..full.len() - 24];
    let claimed: Vec<(Kind, String)> = resources(&tenant_a)
        .into_iter()
        .map(|r| (r.kind, r.id))
        .collect();
    let mut expected = vec![
        (Kind::Worker, "tenant-a-data".to_string()),
        (Kind::Bucket, "tenant-a-data".into()),
        (Kind::Bucket, "tenant-a-jobs-audit".into()),
        (Kind::Database, "tenant-a-data".into()),
        (Kind::Database, "tenant-a-data-catalog".into()),
        (Kind::SecretsStore, STORE.into()),
        (Kind::Secret, source.clone()),
        (Kind::SecretPrefix, publisher.clone()),
        (Kind::SecretPrefix, compute.into()),
    ];
    expected.sort();
    assert_eq!(claimed, expected);
    assert!(source.starts_with("INGEST_SRC_"));
    assert!(compute.starts_with("DO_COMPUTE_"));
    // A sibling in the same team derives different names; only the store is common.
    let common: Vec<Resource> = resources(&june)
        .into_iter()
        .filter(|r| resources(&tenant_a).iter().any(|mine| overlaps(mine, r)))
        .collect();
    assert_eq!(common.len(), 1);
    assert_eq!(common[0].kind, Kind::SecretsStore);

    let (incumbent, mut group) = ingest_incumbent(&account);
    group.admit("tenant-a", group.revision).unwrap();
    group.admit("june", group.revision).unwrap();

    // The whole ingest plan passes, bound to its own names.
    let steps = ingest_steps("tenant-a", &account, team, &store);
    let proof = group.prepare(&tenant_a, &steps).unwrap();
    assert_eq!(proof.resources, resources(&tenant_a));
    group.reserve(&tenant_a, &proof, "tenant-a-apply").unwrap();
    // The store is the account's, recorded once; the minted token is tenant-a's.
    let store_claim = Resource {
        kind: Kind::SecretsStore,
        id: STORE.into(),
    };
    assert_eq!(group.owner(&store_claim).unwrap().owner, SHARED);
    assert!(!group.record_store("june", "tenant-a-apply", &store));
    assert!(group.record_store("tenant-a", "tenant-a-apply", &store));
    assert!(!group.record_store("tenant-a", "tenant-a-apply", &"6".repeat(32)));
    let minted = "7".repeat(32);
    assert!(group.record_token("tenant-a", "tenant-a-apply", &minted));
    assert!(group.finish("tenant-a-apply"));
    assert_eq!(group.store_id(), Some(store.as_str()));
    assert!(
        resources(&tenant_a)
            .iter()
            .filter(|r| r.kind != Kind::SecretsStore)
            .all(|r| group.owner(r).is_some_and(|c| c.owner == "tenant-a"))
    );

    // June reserves its own namespaces beside tenant-a's; the store is not created again.
    let june_steps: Vec<Step> = ingest_steps("june", &account, team, &store)
        .into_iter()
        .skip(1)
        .collect();
    let june_proof = group.prepare(&june, &june_steps).unwrap();
    assert!(
        group
            .prepare(&june, &ingest_steps("june", &account, team, &store))
            .unwrap_err()
            .contains("already exists")
    );
    group.reserve(&june, &june_proof, "june-apply").unwrap();
    assert!(!group.record_token("june", "june-apply", &minted));
    assert!(group.record_token("june", "june-apply", &"8".repeat(32)));
    assert!(group.finish("june-apply"));
    assert_eq!(group.owner(&store_claim).unwrap().owner, SHARED);

    let revoke = |token: &str, bucket: &str| {
        data_step(json!({"step": "revoke_publisher_token", "token": token, "bucket": bucket}))
    };
    assert!(
        group
            .prepare(&tenant_a, &[revoke(&minted, "tenant-a-data")])
            .is_ok()
    );

    // Each cross-instance write is refused: the sibling's or incumbent's slots, token and
    // buckets, another store, another account, and anything account-wide beyond the claims.
    let june_slot = data_publisher::slot_for("june", &"c".repeat(64));
    let noisy_slot = data_publisher::slot_for("incumbent", &"c".repeat(64));
    let upload = serde_json::to_value(&steps[1]).unwrap();
    for (path, field) in [
        ("/publisher/slot", json!(june_slot)),
        ("/publisher/slot", json!(noisy_slot)),
        ("/publisher/bucket", json!("june-data")),
        ("/publisher/store", json!("6".repeat(32))),
        ("/publisher/account", json!("b".repeat(32))),
        ("/digitalocean_compute/account", json!("b".repeat(32))),
        ("/digitalocean_compute/store", json!("6".repeat(32))),
        ("/bucket", json!("june-data")),
        ("/backup", json!("tenant-a-backup")),
        ("/mail_import_audit", json!("tenant-a-jobs-audit")),
    ] {
        let crafted = with_field(upload.clone(), path, field);
        assert!(group.prepare(&tenant_a, &[crafted]).is_err(), "{path}");
    }
    for step in [
        revoke(&"8".repeat(32), "tenant-a-data"),
        revoke(&"9".repeat(32), "tenant-a-data"),
        revoke(&"3".repeat(32), "tenant-a-data"),
        revoke(&minted, "june-data"),
        data_step(json!({"step": "remove_publisher_slot", "store": store,
            "id": "4".repeat(32), "slot": june_slot})),
        data_step(json!({"step": "remove_publisher_slot", "store": store,
            "id": "4".repeat(32), "slot": noisy_slot})),
        data_step(json!({"step": "mint_publisher_token", "bucket": "june-data", "store": store})),
        data_step(
            json!({"step": "mint_publisher_token", "bucket": "tenant-a-data",
            "store": "6".repeat(32)}),
        ),
        data_step(json!({"step": "set_multipart_lifecycle", "bucket": "incumbent-data"})),
        data_step(json!({"step": "set_multipart_lifecycle", "bucket": "tenant-a-jobs-audit"})),
        data_step(
            json!({"step": "create_bucket", "name": "june-jobs-audit", "jurisdiction": null}),
        ),
        data_step(
            json!({"step": "create_bucket", "name": "incumbent-jobs-audit", "jurisdiction": null}),
        ),
        data_step(json!({"step": "create_secrets_store", "name": "pigeon"})),
        data_step(json!({"step": "create_queue", "name": "tenant-a-data-backup"})),
    ] {
        assert!(
            group
                .prepare(&tenant_a, std::slice::from_ref(&step))
                .is_err(),
            "{step:?}"
        );
    }
    assert!(
        group
            .prepare(&june, &[revoke(&minted, "june-data")])
            .is_err()
    );

    // Writes outside a plan (a compute key, a staged source key) reach only its own slots.
    let generation = "a".repeat(24);
    assert!(group.permits_secret(&tenant_a, &compute_slot("tenant-a", team, &generation)));
    assert!(group.permits_secret(&tenant_a, &source));
    assert!(!group.permits_secret(&tenant_a, &compute_slot("june", team, &generation)));
    assert!(!group.permits_secret(&june, &source));
    assert!(!group.permits_secret(&tenant_a, &noisy_slot));
    assert!(!group.permits_secret(&tenant_a, "UNRELATED_SECRET"));
    // The incumbent keeps its own namespace and never reaches a tenant's; its maintenance
    // steps are as before.
    assert!(group.permits_secret(&incumbent, &noisy_slot));
    assert!(!group.permits_secret(&incumbent, &compute_slot("tenant-a", team, &generation)));
    let remove = |slot: &str| {
        data_step(json!({"step": "remove_publisher_slot", "store": store,
            "id": "4".repeat(32), "slot": slot}))
    };
    assert!(group.prepare(&incumbent, &[remove(&noisy_slot)]).is_ok());
    let dawn_slot = data_publisher::slot_for("tenant-a", &"d".repeat(64));
    assert!(group.prepare(&incumbent, &[remove(&dawn_slot)]).is_err());
    assert!(
        group
            .prepare(&incumbent, &[revoke(&minted, "incumbent-data")])
            .is_err()
    );
}

/// What a tenant may enable is still narrow (docs/plans/shared-tenant-ingest.md): Jobs only
/// with its own audit bucket, reserved before it is made and never adopted; ingest only from
/// named DigitalOcean Spaces or Scaleway connections; no Secrets capability, Backblaze, the
/// single-source Scaleway field, backup or email. A tenant
/// plan creates the account's store where a dedicated one waits for it, and a dedicated record
/// with the same profile claims nothing.
#[test]
fn shared_tenant_ingest_keeps_jobs_and_providers_to_its_own() {
    use pigeon_capabilities::instances::{
        data_plan,
        tenancy::{Group, profile_problem, resources},
    };

    let account = "4".repeat(32);
    let team = "team-shared_1";
    let tenant_a = ingest_tenant("tenant-a", &account, team);
    let mut base = serde_json::to_value(&tenant_a).unwrap();
    for (path, value, why) in [
        (
            "/jobs/audit_bucket",
            json!("june-jobs-audit"),
            "own audit bucket",
        ),
        (
            "/jobs/audit_bucket",
            json!("incumbent-jobs-audit"),
            "own audit bucket",
        ),
        ("/cloud/gateway/placement", json!("own_worker"), "inline"),
        // A Backblaze connection without its runner pinned
        // (docs/plans/shared-tenant-backblaze.md).
        (
            "/data/ingest/connections/b2",
            json!({"provider": "backblaze", "name": "b2", "region": "us-west-004",
                "bucket": "source-bucket"}),
            "only from DigitalOcean",
        ),
        // A named Scaleway connection is a tenant's (docs/plans/shared-tenant-scaleway.md);
        // the single-source Scaleway field, with its hand-made Worker secrets, is not.
        (
            "/data/ingest/scaleway",
            json!({"project": "12345678-1234-1234-1234-123456789abc",
                "region": "fr-par", "bucket": "source-bucket"}),
            "only from DigitalOcean",
        ),
        (
            "/data/ingest/source_generations/other",
            json!("h".repeat(43)),
            "only from DigitalOcean",
        ),
        (
            "/data/email_import",
            json!({}),
            "Jobs and DigitalOcean, Scaleway or Backblaze ingest only",
        ),
        (
            "/data/multipart_publisher",
            json!("a".repeat(64)),
            "no hand-made multipart publisher",
        ),
        (
            "/capabilities/secrets",
            json!({}),
            "Jobs and DigitalOcean, Scaleway or Backblaze ingest only",
        ),
    ] {
        let (parent, key) = path.rsplit_once('/').unwrap();
        let mut value_record = base.clone();
        let target = match value_record.pointer_mut(parent) {
            Some(target) => target,
            None => {
                let (grand, middle) = parent.rsplit_once('/').unwrap();
                value_record.pointer_mut(grand).unwrap()[middle] = json!({});
                value_record.pointer_mut(parent).unwrap()
            }
        };
        target[key] = value;
        let record: Instance = serde_json::from_value(value_record).unwrap();
        let refused = profile_problem(&record).unwrap_or_default();
        assert!(refused.contains(why), "{path}: {refused}");
    }

    // Jobs: its own default bucket, reserved before setup creates it; reused only once it is
    // its own; never a sibling's or the incumbent's.
    let (_, mut group) = ingest_incumbent(&account);
    let mut prior = base.clone();
    prior.as_object_mut().unwrap().remove("jobs");
    let prior: Instance = serde_json::from_value(prior).unwrap();
    assert!(
        group
            .jobs_audit_claim(&prior, "tenant-a-jobs-audit")
            .is_err()
    );
    group.admit("tenant-a", group.revision).unwrap();
    assert_eq!(
        group.jobs_audit_claim(&prior, "tenant-a-jobs-audit"),
        Ok(false)
    );
    assert!(
        group
            .jobs_audit_claim(&prior, "incumbent-jobs-audit")
            .is_err()
    );
    assert!(group.jobs_audit_claim(&prior, "tenant-a-data").is_err());
    group
        .claim_jobs_audit(&prior, "tenant-a-jobs-audit")
        .unwrap();
    assert_eq!(
        group.jobs_audit_claim(&prior, "tenant-a-jobs-audit"),
        Ok(true)
    );
    let june = ingest_tenant("june", &account, team);
    group.admit("june", group.revision).unwrap();
    assert!(
        group
            .jobs_audit_claim(&june, "tenant-a-jobs-audit")
            .is_err()
    );
    // Its plan's reservation then holds the bucket it already claimed.
    let proof = group.prepare(&tenant_a, &[]).unwrap();
    group.reserve(&tenant_a, &proof, "apply").unwrap();
    assert!(group.finish("apply"));

    // A tenant's plan creates the account's one store where a dedicated plan waits for it.
    let seen = data_plan::SeenData {
        bucket_exists: true,
        database: Some("db".into()),
        worker_exists: false,
        artifact: Some("artifact".into()),
        mint_due: true,
        mint_store: None,
        ..data_plan::SeenData::default()
    };
    let without_sources = {
        let mut value = serde_json::to_value(&tenant_a).unwrap();
        value["data"]["ingest"]["source_generations"] = json!({});
        serde_json::from_value::<Instance>(value).unwrap()
    };
    let kept = Ledger {
        buckets: vec!["tenant-a-data".into()],
        databases: vec!["tenant-a-data".into()],
        ..Ledger::default()
    };
    let parts = data_plan::data_parts(&without_sources, &seen, &kept, None);
    assert!(parts.store.iter().any(|step| matches!(step,
        Step::CreateSecretsStore { name } if name == "pigeon")));
    assert!(!parts.store.iter().any(Step::stops), "{:?}", parts.store);
    base["shared_sites"] = json!(false);
    base["data"]["ingest"]["source_generations"] = json!({});
    let dedicated: Instance = serde_json::from_value(base).unwrap();
    let parts = data_plan::data_parts(&dedicated, &seen, &kept, None);
    assert!(
        parts
            .store
            .iter()
            .any(|step| matches!(step, Step::Blocked { .. }))
    );
    // A dedicated record claims nothing in an account inventory and is not a tenant.
    assert_eq!(profile_problem(&dedicated), None);
    assert!(resources(&dedicated).is_empty());
    assert!(
        Group::new(account.clone())
            .prepare(&dedicated, &[])
            .is_err()
    );
}

/// A shared account tenant with Scaleway ingest on a Scaleway Instance
/// (docs/plans/shared-tenant-scaleway.md): the Data store in its own Worker, a minted
/// publisher, Jobs with its own audit bucket, and one named Scaleway connection in `project`,
/// its read key staged in the account's Secrets Store.
fn scaleway_tenant(id: &str, account: &str, project: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": account},
        "shared_sites": true,
        "data": {
            "placement": "own_worker",
            "multipart_mint": true,
            "ingest": {
                "connections": {"archive": {
                    "provider": "scaleway", "project": project, "region": "fr-par",
                    "bucket": "source-bucket", "prefix": "canary/"}},
                "source_generations": {"archive": "g".repeat(43)},
            },
        },
        "jobs": {"audit_bucket": format!("{id}-jobs-audit")},
        "version": 1
    }))
    .unwrap()
}

fn scaleway_slot(instance: &str, project: &str, generation: &str) -> String {
    pigeon_ingest::scaleway::ComputePin {
        project: project.into(),
        generation: generation.into(),
    }
    .binding(instance)
    .unwrap()
}

const SCW_PROJECT: &str = "12345678-1234-1234-1234-123456789abc";
const SCW_OTHER_PROJECT: &str = "87654321-4321-4321-4321-cba987654321";

/// A tenant's Data Worker upload binding its own publisher slot and two Scaleway compute
/// generations in `project`.
fn scaleway_upload(id: &str, account: &str, store: &str, project: &str) -> serde_json::Value {
    use pigeon_capabilities::instances::data_publisher;
    let data = format!("{id}-data");
    json!({"step": "upload_data_worker", "name": data, "artifact": "a",
        "bucket": data, "database": data, "module": "m", "replaces": true,
        "publisher": {"account": account, "bucket": data, "store": store,
            "slot": data_publisher::slot_for(id, &"c".repeat(64)),
            "generation": "1", "fingerprint": "c".repeat(64)},
        "scaleway_compute": {"account": account, "store": store, "pins": [
            {"pin": {"project": project, "generation": "e".repeat(24)}, "fingerprint": "f"},
            {"pin": {"project": project, "generation": "a".repeat(24)}, "fingerprint": "f"}]}})
}

/// A shared account tenant may run Scaleway ingest on a Scaleway Instance as an independent
/// connection (docs/plans/shared-tenant-scaleway.md): its own compute slot namespace, keyed to
/// the instance and the project, even in the same Scaleway project as a sibling; its own staged
/// source slot; bound only into its own Data Worker. No sibling or incumbent reaches its slots,
/// in a plan or outside one.
#[test]
fn shared_tenant_scaleway_ingest_claims_only_its_own_compute_namespace() {
    use pigeon_capabilities::ingest::connections;
    use pigeon_capabilities::instances::{
        data_plan, data_publisher,
        tenancy::{
            Kind, Resource, STORE, overlaps, profile_problem, resources, scaleway_compute_prefix,
        },
    };

    let account = "4".repeat(32);
    let store = "5".repeat(32);
    let tenant_a = scaleway_tenant("tenant-a", &account, SCW_PROJECT);
    // The same Scaleway project, but a separate connection.
    let june = scaleway_tenant("june", &account, SCW_PROJECT);
    assert_eq!(profile_problem(&tenant_a), None);
    assert_eq!(profile_problem(&june), None);
    let rules = pigeon_capabilities::instances::record::Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    assert_eq!(
        pigeon_capabilities::instances::record::validate(
            &tenant_a,
            std::slice::from_ref(&june),
            &rules
        ),
        Vec::<String>::new()
    );

    // Exact claims: the Data names, the audit bucket, the store, the staged source slot, the
    // publisher namespace and the Scaleway compute namespace for (tenant-a, project).
    let source = connections::owned_bindings(&tenant_a)
        .unwrap()
        .remove(0)
        .slot;
    let compute = scaleway_compute_prefix("tenant-a", SCW_PROJECT).unwrap();
    let full = scaleway_slot("tenant-a", SCW_PROJECT, &"0".repeat(24));
    assert_eq!(compute, full[..full.len() - 24]);
    assert!(compute.starts_with("SCW_COMPUTE_") && compute.ends_with('_'));
    assert!(source.starts_with("INGEST_SRC_"));
    let mut expected = vec![
        (Kind::Worker, "tenant-a-data".to_string()),
        (Kind::Bucket, "tenant-a-data".into()),
        (Kind::Bucket, "tenant-a-jobs-audit".into()),
        (Kind::Database, "tenant-a-data".into()),
        (Kind::Database, "tenant-a-data-catalog".into()),
        (Kind::SecretsStore, STORE.into()),
        (Kind::Secret, source.clone()),
        (
            Kind::SecretPrefix,
            data_publisher::slot_prefix_for("tenant-a", None),
        ),
        (Kind::SecretPrefix, compute.clone()),
    ];
    expected.sort();
    let claimed: Vec<(Kind, String)> = resources(&tenant_a)
        .into_iter()
        .map(|r| (r.kind, r.id))
        .collect();
    assert_eq!(claimed, expected);
    // Two tenants in one project: disjoint namespaces; only the store is common.
    let june_compute = scaleway_compute_prefix("june", SCW_PROJECT).unwrap();
    assert_ne!(compute, june_compute);
    assert!(!compute.starts_with(&june_compute) && !june_compute.starts_with(&compute));
    let common: Vec<Resource> = resources(&june)
        .into_iter()
        .filter(|r| resources(&tenant_a).iter().any(|mine| overlaps(mine, r)))
        .collect();
    assert_eq!(common.len(), 1);
    assert_eq!(common[0].kind, Kind::SecretsStore);
    // A second project is a second namespace of its own.
    let mut two = serde_json::to_value(&tenant_a).unwrap();
    two["data"]["ingest"]["connections"]["other"] = json!({"provider": "scaleway",
        "project": SCW_OTHER_PROJECT, "region": "nl-ams", "bucket": "other-bucket"});
    let two: Instance = serde_json::from_value(two).unwrap();
    assert_eq!(profile_problem(&two), None);
    let other = scaleway_compute_prefix("tenant-a", SCW_OTHER_PROJECT).unwrap();
    assert!(resources(&two).contains(&Resource {
        kind: Kind::SecretPrefix,
        id: other.clone()
    }));
    assert_ne!(other, compute);

    let (incumbent, mut group) = ingest_incumbent(&account);
    group.admit("tenant-a", group.revision).unwrap();
    group.admit("june", group.revision).unwrap();

    // The whole plan the planner makes for it passes: the store, bucket, D1, migrations and
    // the Data Worker binding its staged source slot and Scaleway compute registry.
    let registry: pigeon_capabilities::ingest::scaleway_compute::Registry = serde_json::from_value(
        scaleway_upload("tenant-a", &account, &store, SCW_PROJECT)["scaleway_compute"].clone(),
    )
    .unwrap();
    let seen = data_plan::SeenData {
        artifact: Some("artifact".into()),
        scaleway_compute: Some(registry),
        source_slots: vec![source.clone()],
        ..data_plan::SeenData::default()
    };
    let parts = data_plan::data_parts(&tenant_a, &seen, &Ledger::default(), None);
    let mut planned = vec![data_step(
        json!({"step": "create_secrets_store", "name": "pigeon"}),
    )];
    planned.extend(parts.store.iter().cloned());
    planned.extend(parts.rest.iter().cloned());
    assert!(!planned.iter().any(Step::stops), "{planned:?}");
    assert!(planned.iter().any(|step| matches!(
        step,
        Step::UploadDataWorker {
            scaleway_compute: Some(_),
            ..
        }
    )));
    let proof = group.prepare(&tenant_a, &planned).unwrap();
    assert_eq!(proof.resources, resources(&tenant_a));

    // With its publisher too; then reserved, and the store recorded.
    let upload = scaleway_upload("tenant-a", &account, &store, SCW_PROJECT);
    let proof = group
        .prepare(&tenant_a, &[data_step(upload.clone())])
        .unwrap();
    group.reserve(&tenant_a, &proof, "tenant-a-apply").unwrap();
    assert!(group.record_store("tenant-a", "tenant-a-apply", &store));
    assert!(group.finish("tenant-a-apply"));
    let june_upload = scaleway_upload("june", &account, &store, SCW_PROJECT);
    let june_proof = group.prepare(&june, &[data_step(june_upload)]).unwrap();
    group.reserve(&june, &june_proof, "june-apply").unwrap();
    assert!(group.finish("june-apply"));
    assert!(
        resources(&tenant_a)
            .iter()
            .filter(|r| r.kind != Kind::SecretsStore)
            .all(|r| group.owner(r).is_some_and(|c| c.owner == "tenant-a"))
    );

    // Crafted uploads: another account or store, a project it does not connect, a Container.
    for (path, field) in [
        ("/scaleway_compute/account", json!("b".repeat(32))),
        ("/scaleway_compute/store", json!("6".repeat(32))),
        ("/scaleway_compute/store", json!("not-a-store")),
        (
            "/scaleway_compute/pins/0/pin/project",
            json!(SCW_OTHER_PROJECT),
        ),
        (
            "/ingest_runtime",
            json!({"image": format!(
                "registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:{}",
                "b".repeat(64)), "revision": "c".repeat(40)}),
        ),
    ] {
        let crafted = with_field(upload.clone(), path, field);
        assert!(group.prepare(&tenant_a, &[crafted]).is_err(), "{path}");
    }

    // Outside a plan (store, register, activate): only its own namespace.
    let generation = "b".repeat(24);
    let slot = |instance: &str, project: &str| scaleway_slot(instance, project, &generation);
    assert!(group.permits_secret(&tenant_a, &slot("tenant-a", SCW_PROJECT)));
    assert!(!group.permits_secret(&tenant_a, &slot("june", SCW_PROJECT)));
    assert!(!group.permits_secret(&june, &slot("tenant-a", SCW_PROJECT)));
    assert!(!group.permits_secret(&tenant_a, &slot("tenant-a", SCW_OTHER_PROJECT)));
    assert!(!group.permits_secret(&tenant_a, &slot("incumbent", SCW_PROJECT)));
    assert!(!group.permits_secret(&june, &source));
    // The incumbent keeps a slot of its own and never reaches a tenant's.
    assert!(group.permits_secret(&incumbent, &slot("incumbent", SCW_PROJECT)));
    assert!(!group.permits_secret(&incumbent, &slot("tenant-a", SCW_PROJECT)));
    assert!(!group.permits_secret(&incumbent, &source));
}

/// A tenant's Scaleway ingest stays on the Scaleway Instance
/// (docs/plans/shared-tenant-scaleway.md): `host: "cloudflare"` and any Container runtime are
/// refused for it, while a dedicated instance keeps both hosts and claims nothing in an account
/// inventory.
#[test]
fn shared_tenant_scaleway_keeps_to_the_instance_host() {
    use pigeon_capabilities::ingest::scaleway_source::{RunHost, record_host};
    use pigeon_capabilities::instances::tenancy::{Group, profile_problem, resources};

    let account = "4".repeat(32);
    let tenant_a = scaleway_tenant("tenant-a", &account, SCW_PROJECT);
    let scaleway = Some("scaleway");
    assert_eq!(
        record_host(&tenant_a, scaleway, &json!({})),
        Ok(RunHost::Instance)
    );
    assert_eq!(
        record_host(&tenant_a, scaleway, &json!({"host": "scaleway"})),
        Ok(RunHost::Instance)
    );
    assert!(
        record_host(&tenant_a, scaleway, &json!({"host": "cloudflare"}))
            .unwrap_err()
            .contains("Scaleway Instance only")
    );

    // A Backblaze connection's Container (docs/plans/shared-tenant-backblaze.md) is admitted,
    // but it does not open the Container host to the Scaleway connection.
    let mut runtime = serde_json::to_value(&tenant_a).unwrap();
    runtime["data"]["ingest"]["connections"]["b2"] = json!({
        "provider": "backblaze", "name": "b2", "region": "ca-east-006", "bucket": "b2-source",
        "runtime": {"image": format!(
            "registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:{}", "b".repeat(64)),
            "revision": "c".repeat(40)}});
    let runtime: Instance = serde_json::from_value(runtime).unwrap();
    assert_eq!(profile_problem(&runtime), None);
    assert!(record_host(&runtime, scaleway, &json!({"host": "cloudflare"})).is_err());
    let scaleway_binding = pigeon_capabilities::ingest::connections::binding(&runtime, "archive");
    assert!(
        pigeon_capabilities::ingest::backblaze::tenant_custody(
            &runtime,
            Some(scaleway_binding.unwrap()),
            true
        )
        .is_err()
    );
    // A runner in another account's registry is refused.
    let mut foreign = serde_json::to_value(&runtime).unwrap();
    foreign["data"]["ingest"]["connections"]["b2"]["runtime"]["image"] = json!(format!(
        "registry.cloudflare.com/{}/pigeon-ingest-runner@sha256:{}",
        "9".repeat(32),
        "b".repeat(64)
    ));
    let foreign: Instance = serde_json::from_value(foreign).unwrap();
    assert!(profile_problem(&foreign).is_some());

    // Dedicated: unchanged, both hosts, no claims, not a tenant.
    let mut dedicated = serde_json::to_value(&tenant_a).unwrap();
    dedicated["shared_sites"] = json!(false);
    let dedicated: Instance = serde_json::from_value(dedicated).unwrap();
    assert_eq!(profile_problem(&dedicated), None);
    assert!(resources(&dedicated).is_empty());
    assert_eq!(
        record_host(&dedicated, scaleway, &json!({"host": "cloudflare"})),
        Ok(RunHost::Container)
    );
    assert!(Group::new(account).prepare(&dedicated, &[]).is_err());
}

/// A shared account tenant with a Backblaze B2 connection run in a Cloudflare Container on its
/// own Data Worker (docs/plans/shared-tenant-backblaze.md): the read key staged in the owning
/// account, a minted publisher, its own Jobs audit bucket, and the runner pinned by digest in
/// this account's registry (`runner` is the digest's repeated hex character).
fn b2_tenant(id: &str, account: &str, runner: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": account},
        "shared_sites": true,
        "data": {
            "placement": "own_worker",
            "multipart_mint": true,
            "ingest": {
                "connections": {"b2-example": {
                    "provider": "backblaze", "name": "b2-example", "region": "ca-east-006",
                    "bucket": "example-source-bucket",
                    "runtime": b2_runtime(account, runner)}},
                "source_generations": {"b2-example": "g".repeat(43)},
            },
        },
        "jobs": {"audit_bucket": format!("{id}-jobs-audit")},
        "version": 1
    }))
    .unwrap()
}

fn b2_runtime(account: &str, runner: &str) -> serde_json::Value {
    json!({"image": format!(
        "registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:{}", runner.repeat(64)),
        "revision": "c".repeat(40)})
}

/// A tenant's Data Worker upload attaching its ingest Container, with its publisher.
fn b2_upload(id: &str, account: &str, store: &str, runner: &str) -> serde_json::Value {
    use pigeon_capabilities::instances::data_publisher;
    let data = format!("{id}-data");
    json!({"step": "upload_data_worker", "name": data, "artifact": "a",
        "bucket": data, "database": data, "catalog": format!("{data}-catalog"), "module": "m",
        "replaces": true, "ingest_runtime": b2_runtime(account, runner),
        "publisher": {"account": account, "bucket": data, "store": store,
            "slot": data_publisher::slot_for(id, &"c".repeat(64)),
            "generation": "1", "fingerprint": "c".repeat(64)}})
}

/// A shared account tenant may run Backblaze B2 ingest in a Cloudflare Container attached to its
/// own `{instance}-data` Worker, as an independent connection
/// (docs/plans/shared-tenant-backblaze.md): it claims its Container application beside its Data
/// names and its staged source slot; its plan attaches only that application, from a digest in
/// this account's registry; no sibling or incumbent reaches its application or slot, and it
/// reaches none of theirs, in a plan or outside one.
#[test]
fn shared_tenant_backblaze_runs_only_its_own_container() {
    use pigeon_capabilities::ingest::connections;
    use pigeon_capabilities::instances::{
        data_ingest_runtime::{self, Ownership},
        data_plan, data_publisher,
        tenancy::{Kind, Resource, STORE, container_app, profile_problem, resources},
    };

    let account = "4".repeat(32);
    let store = "5".repeat(32);
    let tenant_a = b2_tenant("tenant-a", &account, "b");
    // The same bucket and runner digest: still a separate connection and Container.
    let june = b2_tenant("june", &account, "b");
    assert_eq!(profile_problem(&tenant_a), None);
    assert_eq!(profile_problem(&june), None);
    let rules = pigeon_capabilities::instances::record::Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    assert_eq!(
        pigeon_capabilities::instances::record::validate(
            &tenant_a,
            std::slice::from_ref(&june),
            &rules
        ),
        Vec::<String>::new()
    );

    // Exact claims: the Data names, the audit bucket, the Container application, the store,
    // the staged source slot and the publisher namespace. The image is never claimed.
    let source = connections::owned_bindings(&tenant_a)
        .unwrap()
        .remove(0)
        .slot;
    assert!(source.starts_with("INGEST_SRC_"));
    assert_eq!(
        container_app(&tenant_a).as_deref(),
        Some("tenant-a-data-ingest")
    );
    assert_eq!(
        data_ingest_runtime::application_name("tenant-a-data"),
        "tenant-a-data-ingest"
    );
    let mut expected = vec![
        (Kind::Worker, "tenant-a-data".to_string()),
        (Kind::Bucket, "tenant-a-data".into()),
        (Kind::Bucket, "tenant-a-jobs-audit".into()),
        (Kind::Database, "tenant-a-data".into()),
        (Kind::Database, "tenant-a-data-catalog".into()),
        (Kind::SecretsStore, STORE.into()),
        (Kind::Secret, source.clone()),
        (
            Kind::SecretPrefix,
            data_publisher::slot_prefix_for("tenant-a", None),
        ),
        (Kind::ContainerApp, "tenant-a-data-ingest".into()),
    ];
    expected.sort();
    let claimed: Vec<(Kind, String)> = resources(&tenant_a)
        .into_iter()
        .map(|r| (r.kind, r.id))
        .collect();
    assert_eq!(claimed, expected);

    // Record rules: each Backblaze connection pins the one runner, in this account's registry
    // at a digest and a full revision; never the single-source field, inline Data or a backup.
    let variant = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut value = serde_json::to_value(&tenant_a).unwrap();
        edit(&mut value);
        serde_json::from_value::<Instance>(value).unwrap()
    };
    let conn = "/data/ingest/connections/b2-example";
    for (why, refused) in [
        (
            "no runner",
            variant(&|v| {
                v.pointer_mut(conn)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove("runtime");
            }),
        ),
        (
            "a tag",
            variant(&|v| {
                v.pointer_mut(conn).unwrap()["runtime"]["image"] = json!(format!(
                    "registry.cloudflare.com/{account}/pigeon-ingest-runner:latest"
                ))
            }),
        ),
        (
            "another account's registry",
            variant(&|v| {
                v.pointer_mut(conn).unwrap()["runtime"] = b2_runtime(&"9".repeat(32), "b")
            }),
        ),
        (
            "a short revision",
            variant(&|v| v.pointer_mut(conn).unwrap()["runtime"]["revision"] = json!("cccccccc")),
        ),
        (
            "two runners",
            variant(&|v| {
                v["data"]["ingest"]["connections"]["second"] = json!({
                    "provider": "backblaze", "name": "second", "region": "ca-east-006",
                    "bucket": "second-bucket", "runtime": b2_runtime(&account, "d")})
            }),
        ),
        (
            "the single-source field",
            variant(&|v| {
                v["data"]["ingest"]["backblaze"] = json!({"name": "legacy",
                    "region": "ca-east-006", "bucket": "legacy-bucket",
                    "runtime": b2_runtime(&account, "b")})
            }),
        ),
        (
            "an inline store",
            variant(&|v| v["data"]["placement"] = json!("inline")),
        ),
    ] {
        assert!(profile_problem(&refused).is_some(), "{why}");
    }

    // The incumbent's applied Container is reserved to it, though its footprint lists none.
    let (incumbent, mut group) = ingest_incumbent(&account);
    group.incumbent.as_mut().unwrap().runtime = Some(Ownership {
        worker: "incumbent-data".into(),
        namespace: "8".repeat(32),
        application: "incumbent-data-ingest".into(),
        runtime: serde_json::from_value(b2_runtime(&account, "b")).unwrap(),
    });
    group.admit("tenant-a", group.revision).unwrap();
    group.admit("june", group.revision).unwrap();
    let app = |id: &str| Resource {
        kind: Kind::ContainerApp,
        id: id.into(),
    };
    assert!(
        group
            .conflict("tenant-a", &app("incumbent-data-ingest"))
            .is_some_and(|c| c.owner == "incumbent")
    );

    // The whole plan the planner makes for it passes: the store, bucket, D1s, migrations and
    // the Data Worker binding its staged source slot and attaching its Container.
    let seen = data_plan::SeenData {
        artifact: Some("artifact".into()),
        source_slots: vec![source.clone()],
        ..data_plan::SeenData::default()
    };
    let parts = data_plan::data_parts(&tenant_a, &seen, &Ledger::default(), None);
    let mut planned = vec![data_step(
        json!({"step": "create_secrets_store", "name": "pigeon"}),
    )];
    planned.extend(parts.store.iter().cloned());
    planned.extend(parts.rest.iter().cloned());
    assert!(!planned.iter().any(Step::stops), "{planned:?}");
    assert!(planned.iter().any(|step| matches!(
        step,
        Step::UploadDataWorker { name, ingest_runtime: Some(runtime), .. }
        if name == "tenant-a-data" && Some(runtime) == data_ingest_runtime::configured(&tenant_a)
    )));
    let proof = group.prepare(&tenant_a, &planned).unwrap();
    assert_eq!(proof.resources, resources(&tenant_a));

    // Before the claim, an application under its name is a conflict, never adopted.
    let ledger = Ledger {
        workers: vec![("tenant-a-data".into(), "m".into())],
        ..Ledger::default()
    };
    let namespace = "6".repeat(32);
    let existing = vec![("tenant-a-data-ingest".to_string(), Some(namespace.clone()))];
    assert!(
        group
            .verify_container_apps(&tenant_a, &ledger, &[], None)
            .is_ok()
    );
    assert!(
        group
            .verify_container_apps(&tenant_a, &ledger, &existing, Some(&namespace))
            .is_err()
    );

    // Reserved by its approved apply: its application is its own.
    let upload = b2_upload("tenant-a", &account, &store, "b");
    let proof = group
        .prepare(&tenant_a, &[data_step(upload.clone())])
        .unwrap();
    group.reserve(&tenant_a, &proof, "tenant-a-apply").unwrap();
    assert!(group.record_store("tenant-a", "tenant-a-apply", &store));
    assert!(group.finish("tenant-a-apply"));
    assert_eq!(
        group.owner(&app("tenant-a-data-ingest")).unwrap().owner,
        "tenant-a"
    );
    let june_upload = b2_upload("june", &account, &store, "b");
    let june_proof = group.prepare(&june, &[data_step(june_upload)]).unwrap();
    group.reserve(&june, &june_proof, "june-apply").unwrap();
    assert!(group.finish("june-apply"));
    assert_eq!(group.owner(&app("june-data-ingest")).unwrap().owner, "june");

    // Its own application, serving its own Worker's namespace, after pigeon uploaded it.
    assert!(
        group
            .verify_container_apps(&tenant_a, &ledger, &existing, Some(&namespace))
            .is_ok()
    );
    for (ledger, apps, served) in [
        // Serving another namespace, or its Worker has none.
        (
            ledger.clone(),
            vec![("tenant-a-data-ingest".to_string(), Some("7".repeat(32)))],
            Some(namespace.as_str()),
        ),
        (ledger.clone(), existing.clone(), None),
        // A Worker pigeon did not upload.
        (
            Ledger::default(),
            existing.clone(),
            Some(namespace.as_str()),
        ),
    ] {
        assert!(
            group
                .verify_container_apps(&tenant_a, &ledger, &apps, served)
                .is_err()
        );
    }
    // A sibling's application is its own, never tenant-a's, and the other way round.
    let june_ledger = Ledger {
        workers: vec![("june-data".into(), "m".into())],
        ..Ledger::default()
    };
    let june_apps = vec![("june-data-ingest".to_string(), Some(namespace.clone()))];
    assert!(
        group
            .verify_container_apps(&june, &june_ledger, &june_apps, Some(&namespace))
            .is_ok()
    );
    assert!(
        group
            .verify_container_apps(&june, &ledger, &june_apps, Some(&namespace))
            .is_err()
    );
    assert!(
        group
            .conflict("june", &app("tenant-a-data-ingest"))
            .is_some()
    );
    assert!(
        group
            .conflict("tenant-a", &app("june-data-ingest"))
            .is_some()
    );

    // Crafted uploads: a foreign registry, a tag, a short revision, a runner other than its
    // record's, another Worker's Container, another Secrets Store.
    for (path, field) in [
        ("/ingest_runtime", b2_runtime(&"9".repeat(32), "b")),
        (
            "/ingest_runtime/image",
            json!(format!(
                "registry.cloudflare.com/{account}/pigeon-ingest-runner:latest"
            )),
        ),
        ("/ingest_runtime/revision", json!("cccccccc")),
        ("/ingest_runtime", b2_runtime(&account, "d")),
        ("/name", json!("june-data")),
        ("/name", json!("incumbent-data")),
        ("/publisher/store", json!("6".repeat(32))),
    ] {
        let crafted = with_field(upload.clone(), path, field);
        assert!(group.prepare(&tenant_a, &[crafted]).is_err(), "{path}");
    }
    assert!(
        group
            .prepare(
                &tenant_a,
                &[data_step(b2_upload("june", &account, &store, "b"))]
            )
            .is_err()
    );
    // A tenant without a Backblaze connection attaches no Container at all.
    let dig = ingest_tenant("dig", &account, "team-shared_1");
    group.admit("dig", group.revision).unwrap();
    assert_eq!(container_app(&dig), None);
    let mut dig_upload = b2_upload("dig", &account, &store, "b");
    dig_upload.as_object_mut().unwrap().remove("publisher");
    assert!(group.prepare(&dig, &[data_step(dig_upload)]).is_err());

    // Outside a plan: only its own staged source slot.
    let june_source = connections::owned_bindings(&june).unwrap().remove(0).slot;
    assert_ne!(source, june_source);
    assert!(group.permits_secret(&tenant_a, &source));
    assert!(!group.permits_secret(&tenant_a, &june_source));
    assert!(!group.permits_secret(&june, &source));
    assert!(!group.permits_secret(&incumbent, &source));

    // The incumbent's maintenance is as before; it never attaches a tenant's Container.
    assert!(
        group
            .prepare(
                &incumbent,
                &[data_step(
                    json!({"step": "migrate", "database": "incumbent-data",
                    "migrations": ["maintenance"]})
                )]
            )
            .is_ok()
    );
    let mut noisy_upload = b2_upload("incumbent", &account, &store, "b");
    noisy_upload.as_object_mut().unwrap().remove("publisher");
    noisy_upload.as_object_mut().unwrap().remove("catalog");
    assert!(
        group
            .prepare(&incumbent, &[data_step(noisy_upload)])
            .is_err()
    );
    assert!(
        group
            .verify_container_apps(&incumbent, &Ledger::default(), &existing, None)
            .is_ok()
    );
}

#[test]
fn incumbent_data_upload_carries_only_its_approved_runtime_and_owned_namespace() {
    use pigeon_capabilities::instances::{
        data_ingest_runtime::Ownership,
        tenancy::{Claim, Group, Kind, Resource},
    };

    let account = "1".repeat(32);
    let mut value = serde_json::to_value(b2_tenant("person-a", &account, "b")).unwrap();
    value["shared_sites"] = json!(false);
    value["data"]["multipart_mint"] = json!(false);
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let namespace = "8".repeat(32);
    let app = "person-a-data-ingest".to_string();
    let ledger = Ledger {
        workers: vec![("person-a-data".into(), "data".into())],
        buckets: vec!["person-a-data".into()],
        databases: vec!["person-a-data".into(), "person-a-data-catalog".into()],
        ..Default::default()
    };
    let ownership = Ownership {
        worker: "person-a-data".into(),
        namespace: namespace.clone(),
        application: app.clone(),
        runtime: serde_json::from_value(b2_runtime(&account, "b")).unwrap(),
    };
    let mut group = Group::with_incumbent(&incumbent, &ledger, Some(ownership)).unwrap();
    group.incumbent.as_mut().unwrap().adoption =
        Some(pigeon_capabilities::instances::tenancy::Adoption {
            linked_ms: 1,
            ledger_digest: "ledger".into(),
            evidence_digest: "evidence".into(),
            converted_ms: 1,
        });
    let mut upload = b2_upload("person-a", &account, &"4".repeat(32), "b");
    upload.as_object_mut().unwrap().remove("publisher");
    assert!(
        group
            .prepare(&incumbent, &[data_step(upload.clone())])
            .is_ok()
    );

    for (path, field) in [
        ("/ingest_runtime", b2_runtime(&"9".repeat(32), "b")),
        ("/ingest_runtime", b2_runtime(&account, "c")),
        ("/ingest_runtime", json!(null)),
        ("/ingest_runtime/revision", json!("ccccccc")),
        (
            "/ingest_runtime/image",
            json!(format!(
                "registry.cloudflare.com/{account}/pigeon-ingest-runner:latest"
            )),
        ),
        ("/name", json!("sibling-data")),
    ] {
        assert!(
            group
                .prepare(&incumbent, &[with_field(upload.clone(), path, field)])
                .is_err(),
            "{path}"
        );
    }

    let existing = [(app.clone(), Some(namespace.clone()))];
    assert!(
        group
            .verify_container_apps(&incumbent, &ledger, &existing, Some(&namespace))
            .is_ok()
    );
    assert!(
        group
            .verify_container_apps(&incumbent, &ledger, &existing, None)
            .is_err()
    );
    assert!(
        group
            .verify_container_apps(&incumbent, &ledger, &[], Some(&namespace))
            .is_err()
    );
    let wrong_namespace = "a".repeat(32);
    let different = [(app.clone(), Some(wrong_namespace.clone()))];
    assert!(
        group
            .verify_container_apps(&incumbent, &ledger, &different, Some(&wrong_namespace))
            .is_err()
    );

    group.claims.push(Claim {
        resource: Resource {
            kind: Kind::ContainerApp,
            id: app,
        },
        owner: "sibling".into(),
        provider_id: None,
    });
    assert!(
        group
            .verify_container_apps(&incumbent, &ledger, &existing, Some(&namespace))
            .is_err()
    );
    assert!(group.prepare(&incumbent, &[data_step(upload)]).is_err());
}

/// A tenant's Backblaze run keeps its key in its own account
/// (docs/plans/shared-tenant-backblaze.md): only a named Backblaze connection staged with "Use
/// owning account" may run on its Container; a dedicated instance's Backblaze is unchanged.
#[test]
fn shared_tenant_backblaze_run_needs_its_owned_key() {
    use pigeon_capabilities::ingest::{backblaze::tenant_custody, connections};
    use pigeon_capabilities::instances::{
        data_ingest_runtime,
        tenancy::{Group, container_app, profile_problem, resources},
    };

    let account = "4".repeat(32);
    let tenant_a = b2_tenant("tenant-a", &account, "b");
    let binding = connections::binding(&tenant_a, "b2-example").unwrap();
    assert!(
        connections::owned_reference(&tenant_a, "b2-example")
            .unwrap()
            .is_some()
    );
    assert_eq!(tenant_custody(&tenant_a, Some(binding), true), Ok(()));
    // The platform-sealed key carried in the start request, or the single-source field.
    assert!(
        tenant_custody(&tenant_a, Some(binding), false)
            .unwrap_err()
            .contains("owning account")
    );
    assert!(tenant_custody(&tenant_a, None, false).is_err());
    // Before "Use owning account" the record is admissible, but has no staged slot to run.
    let mut staged = serde_json::to_value(&tenant_a).unwrap();
    staged["data"]["ingest"]
        .as_object_mut()
        .unwrap()
        .remove("source_generations");
    let staged: Instance = serde_json::from_value(staged).unwrap();
    assert_eq!(profile_problem(&staged), None);
    assert!(
        connections::owned_reference(&staged, "b2-example")
            .unwrap()
            .is_none()
    );

    // Dedicated: unchanged. No claims, no inventory, both custody paths, the same runtime rule.
    let mut dedicated = serde_json::to_value(&tenant_a).unwrap();
    dedicated["shared_sites"] = json!(false);
    let dedicated: Instance = serde_json::from_value(dedicated).unwrap();
    assert_eq!(profile_problem(&dedicated), None);
    assert!(resources(&dedicated).is_empty());
    assert_eq!(container_app(&dedicated), None);
    assert_eq!(data_ingest_runtime::record_problem(&dedicated), None);
    let dedicated_binding = connections::binding(&dedicated, "b2-example").unwrap();
    assert_eq!(
        tenant_custody(&dedicated, Some(dedicated_binding), false),
        Ok(())
    );
    assert_eq!(tenant_custody(&dedicated, None, false), Ok(()));
    assert!(Group::new(account).prepare(&dedicated, &[]).is_err());
}

#[test]
fn incumbent_credential_write_reserves_only_the_reviewed_slot() {
    use pigeon_capabilities::ingest::connections;
    use pigeon_capabilities::instances::tenancy::{IncumbentReview, Kind, Resource};

    let account = "4".repeat(32);
    let store = "5".repeat(32);
    let provider = "6".repeat(32);
    let (_, mut group) = ingest_incumbent(&account);
    let mut incumbent = b2_tenant("incumbent", &account, "b");
    incumbent.shared_sites = false;
    let owner = group.incumbent.as_mut().unwrap();
    incumbent.version = owner.record_version + 1;
    let slot = connections::owned_bindings(&incumbent)
        .unwrap()
        .remove(0)
        .slot;
    let resource = Resource {
        kind: Kind::Secret,
        id: slot.clone(),
    };

    assert!(
        group
            .begin_secret_write(&incumbent, &store, &slot, "apply")
            .is_err()
    );
    let owner = group.incumbent.as_mut().unwrap();
    owner.record_version = incumbent.version;
    owner.review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 2,
    });
    assert!(
        group
            .begin_secret_write(&incumbent, &store, "OTHER_SLOT", "apply")
            .is_err()
    );
    assert_eq!(
        group.begin_secret_write(&incumbent, &store, &slot, "apply"),
        Ok((true, None))
    );
    assert!(
        group
            .begin_secret_write(&incumbent, &store, &slot, "racing")
            .is_err()
    );
    assert_eq!(
        group.conflict("sibling", &resource).unwrap().owner,
        "incumbent"
    );
    assert!(!group.record_secret_write("sibling", "apply", &slot, &provider));
    assert!(group.record_secret_write("incumbent", "apply", &slot, &provider));
    assert!(group.finish("apply"));
    assert!(
        group
            .begin_secret_write(&incumbent, &"7".repeat(32), &slot, "retry")
            .is_err()
    );
    assert_eq!(
        group.begin_secret_write(&incumbent, &store, &slot, "retry"),
        Ok((true, Some(provider)))
    );
}

#[test]
fn incumbent_jobs_requires_a_new_reviewed_bucket_and_provisioning_receipt() {
    use pigeon_capabilities::instances::tenancy::{Group, IncumbentReview, Kind, Resource};
    let account = "a".repeat(32);
    let prior = tenant(
        "tenant-a",
        &account,
        "tenant-a-site",
        "tenant-a-public",
        "tenant-a.shared.example",
    );
    let ledger = Ledger {
        buckets: vec!["tenant-a-public".into()],
        workers: vec![("tenant-a-site".into(), "digest".into())],
        domains: vec!["tenant-a.shared.example".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&prior, &ledger, None).unwrap();
    let mut next = serde_json::to_value(&prior).unwrap();
    next["jobs"] = json!({"audit_bucket": "tenant-a-public"});
    let conflicting: Instance = serde_json::from_value(next.clone()).unwrap();
    assert!(group.incumbent_edit(&prior, &conflicting).is_err());
    next["jobs"] = json!({"audit_bucket": "tenant-a-jobs-audit"});
    next["version"] = json!(prior.version + 1);
    let next: Instance = serde_json::from_value(next).unwrap();
    assert!(group.incumbent_edit(&prior, &next).is_ok());

    let name = "tenant-a-jobs-audit".to_string();
    let step = Step::CreateJobsAuditBucket { name: name.clone() };
    assert!(group.prepare(&next, std::slice::from_ref(&step)).is_err());

    let owner = group.incumbent.as_mut().unwrap();
    owner.record_version = next.version;
    owner.review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 2,
    });
    let proof = group.prepare(&next, std::slice::from_ref(&step)).unwrap();
    group.reserve(&next, &proof, "apply").unwrap();
    assert_eq!(
        group
            .owner(&Resource {
                kind: Kind::Bucket,
                id: name.clone()
            })
            .unwrap()
            .owner,
        next.id
    );
    assert!(!group.incumbent_jobs_writable(&next, &ledger, &name));
    let mut ledger = ledger;
    plan::record(&mut ledger, &step);
    assert!(group.incumbent_jobs_writable(&next, &ledger, &name));

    let (legacy, group) = ingest_incumbent(&account);
    let name = "incumbent-jobs-audit".to_string();
    assert!(
        group
            .prepare(&legacy, &[Step::CreateJobsAuditBucket { name }])
            .is_err()
    );
}

#[test]
fn reviewed_incumbent_reserves_new_site_names_without_overlapping_siblings() {
    use pigeon_capabilities::instances::tenancy::{Group, IncumbentReview, Kind, Resource};

    let account = "a".repeat(32);
    let old = tenant(
        "owner",
        &account,
        "owner-worker",
        "old-site-bucket",
        "old.shared.example",
    );
    let ledger = Ledger {
        workers: vec![("owner-worker".into(), "old-digest".into())],
        buckets: vec!["old-site-bucket".into()],
        domains: vec!["old.shared.example".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&old, &ledger, None).unwrap();
    let mut record = tenant(
        &old.id,
        &account,
        "owner-worker",
        "new-site-bucket",
        "new.shared.example",
    );
    record.version = 2;
    let hostname = "new.shared.example";
    let mut seen = empty_account(&account, hostname);
    seen.worker_exists = true;
    let steps = plan::plan(&record, &seen, &ledger, None);
    assert!(
        steps.iter().any(
            |step| matches!(step, Step::CreateBucket { name, .. } if name == "new-site-bucket")
        )
    );
    assert!(steps.iter().any(
        |step| matches!(step, Step::AttachDomain { hostname: domain, .. } if domain == hostname)
    ));
    assert!(group.prepare(&record, &steps).is_err());

    let owner = group.incumbent.as_mut().unwrap();
    owner.record_version = record.version;
    owner.zones.insert("approved-zone".into());
    owner.review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 2,
    });
    let south = shared(tenant(
        "south",
        &account,
        "south-worker",
        "south-bucket",
        "south.shared.example",
    ));
    group.admit(&south.id, group.revision).unwrap();
    let mut south_seen = empty_account(&account, "south.shared.example");
    south_seen.domains[0].zone_id = Some("sibling-zone".into());
    let south_steps = plan::plan(&south, &south_seen, &Ledger::default(), None);
    let south_proof = group.prepare(&south, &south_steps).unwrap();
    group.reserve(&south, &south_proof, "south-apply").unwrap();
    assert!(group.finish("south-apply"));
    assert!(
        group
            .prepare(
                &record,
                &[Step::CreateBucket {
                    name: "south-bucket".into(),
                    jurisdiction: None,
                    protected: false,
                }]
            )
            .is_err()
    );
    let sibling_zone = Step::AttachDomain {
        hostname: hostname.into(),
        zone_id: "sibling-zone".into(),
        worker: "owner-worker".into(),
    };
    assert!(group.prepare(&record, &[sibling_zone]).is_err());
    assert!(
        group
            .prepare(
                &south,
                &initial_plan(&south, &account, "south.shared.example")
            )
            .is_err()
    );

    let mut appeared = seen.clone();
    appeared.bucket_exists = true;
    assert!(
        group
            .verify_observed(&record, &ledger, &appeared, &[])
            .is_err()
    );
    group.verify_observed(&record, &ledger, &seen, &[]).unwrap();
    let proof = group.prepare(&record, &steps).unwrap();
    group.reserve(&record, &proof, "owner-apply").unwrap();
    assert!(group.record_domain(&record.id, "owner-apply", hostname, "new-provider-id"));
    assert!(group.finish("owner-apply"));
    for (kind, id) in [
        (Kind::Bucket, "new-site-bucket"),
        (Kind::Bucket, "old-site-bucket"),
        (Kind::Domain, hostname),
    ] {
        let claim = group
            .owner(&Resource {
                kind,
                id: id.into(),
            })
            .unwrap();
        assert_eq!(claim.owner, record.id);
    }
    let colliding = shared(tenant(
        "south",
        &account,
        "south-worker",
        "new-site-bucket",
        "south.shared.example",
    ));
    assert!(group.prepare(&colliding, &[]).is_err());

    let mut owned = ledger;
    owned.buckets.push("new-site-bucket".into());
    owned.domains.push(hostname.into());
    appeared.domains[0].service = Some("owner-worker".into());
    group
        .verify_observed(
            &record,
            &owned,
            &appeared,
            &[(hostname.into(), Some("new-provider-id".into()))],
        )
        .unwrap();
    assert!(
        group
            .verify_observed(
                &record,
                &owned,
                &appeared,
                &[(hostname.into(), Some("replacement".into()))],
            )
            .is_err()
    );
}

#[test]
fn reviewed_incumbent_adopts_only_its_workers_domain_and_retries_its_receipt() {
    use pigeon_capabilities::instances::tenancy::{
        Group, IncumbentReview, evidence::DomainEvidence,
    };

    let account = "a".repeat(32);
    let original = tenant(
        "owner",
        &account,
        "owner-worker",
        "owner-bucket",
        "old.shared.example",
    );
    let mut ledger = Ledger {
        workers: vec![("owner-worker".into(), "old-digest".into())],
        buckets: vec!["owner-bucket".into()],
        domains: vec!["old.shared.example".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&original, &ledger, None).unwrap();
    let hostname = "new.shared.example";
    let record = tenant("owner", &account, "owner-worker", "owner-bucket", hostname);
    let owner = group.incumbent.as_mut().unwrap();
    owner.zones.insert("approved-zone".into());
    owner.review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 2,
    });

    let mut seen = empty_account(&account, hostname);
    seen.worker_exists = true;
    seen.domains[0].service = Some("other-worker".into());
    let observed = [(hostname.into(), Some("live-attachment".into()))];
    assert!(
        group
            .verify_observed(&record, &ledger, &seen, &observed)
            .is_err()
    );
    seen.domains[0].service = Some("owner-worker".into());
    group
        .verify_observed(&record, &ledger, &seen, &observed)
        .unwrap();
    let adoption = Step::AdoptDomain {
        hostname: hostname.into(),
        worker: "owner-worker".into(),
        attachment: Some(DomainEvidence {
            hostname: hostname.into(),
            provider_id: "live-attachment".into(),
            zone_id: "approved-zone".into(),
        }),
    };
    let proof = group
        .prepare(&record, std::slice::from_ref(&adoption))
        .unwrap();
    group.reserve(&record, &proof, "apply").unwrap();
    assert!(group.record_domain(&record.id, "apply", hostname, "live-attachment"));
    assert!(group.finish("apply"));
    // A failed ledger write after the provider ID is recorded permits retry of that same ID.
    group
        .verify_observed(&record, &ledger, &seen, &observed)
        .unwrap();
    assert!(!group.record_domain(&record.id, "old-apply", hostname, "live-attachment"));
    plan::record(&mut ledger, &adoption);
    group
        .verify_observed(&record, &ledger, &seen, &observed)
        .unwrap();
    seen.domains[0].zone_id = Some("other-zone".into());
    assert!(
        group
            .verify_observed(&record, &ledger, &seen, &observed)
            .is_err()
    );
}

/// A Data-only tenant with Jobs and a B2 backup (docs/plans/shared-tenant-backup.md).
fn backup_tenant(id: &str, account: &str) -> Instance {
    serde_json::from_value(json!({
        "id": id,
        "title": id,
        "account": {"kind": "linked", "account_id": account},
        "shared_sites": true,
        "data": {
            "placement": "own_worker",
            "backup": {"bucket": "example-backup-bucket".to_string(),
                "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006"},
        },
        "jobs": {"audit_bucket": format!("{id}-jobs-audit")},
        "version": 1
    }))
    .unwrap()
}

/// The backup steps a tenant's plan writes, all named for its own Data store.
fn backup_steps(record: &Instance) -> Vec<Step> {
    use pigeon_capabilities::instances::data_plan;
    let data = format!("{}-data", record.id);
    let queue = format!("{data}-backup");
    let dlq = format!("{data}-backup-dlq");
    vec![
        data_step(json!({"step": "create_queue", "name": dlq})),
        data_step(json!({"step": "create_queue", "name": queue})),
        data_step(
            json!({"step": "upload_data_worker", "name": data, "artifact": "a",
            "bucket": data, "database": data, "catalog": format!("{data}-catalog"),
            "backup": "example-backup-bucket", "module": "m",
            "replaces": false}),
        ),
        data_step(json!({"step": "configure_backup_consumer", "queue": queue,
            "worker": data, "dead_letter": dlq})),
        data_step(json!({"step": "add_bucket_notification", "bucket": data, "queue": queue})),
        data_step(json!({"step": "queue_backup_inventory", "queue": queue,
            "generation": data_plan::backup_generation(record).unwrap()})),
    ]
}

/// A shared account tenant may back up its own Data store to B2
/// (docs/plans/shared-tenant-backup.md): its own queues, Data Worker, key slot and Jobs audit
/// bucket, never a sibling's or the incumbent's; an existing queue it does not hold is a
/// conflict; and the incumbent's backup path is as before.
#[test]
fn shared_tenant_backup_uses_only_its_own_queues_slot_and_audit() {
    use pigeon_capabilities::data_store;
    use pigeon_capabilities::instances::{
        data_mint::Minted,
        data_plan, data_publisher,
        tenancy::{
            Claim, Group, Kind, Resource, STORE, profile_problem, resources, secret_resources,
            tenant_backup_slot,
        },
    };

    let account = "4".repeat(32);
    let a = backup_tenant("tenant-a", &account);
    let b = backup_tenant("tenant-b", &account);
    assert_eq!(profile_problem(&a), None);
    let rules = pigeon_capabilities::instances::record::Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &[],
        reserved_workers: &[],
        platform_worker: "pigeon-platform",
    };
    assert_eq!(
        pigeon_capabilities::instances::record::validate(&a, std::slice::from_ref(&b), &rules),
        Vec::<String>::new()
    );
    // The backup is audited in its own Jobs bucket only.
    for jobs in [json!(null), json!({"audit_bucket": "tenant-b-jobs-audit"})] {
        let mut value = serde_json::to_value(&a).unwrap();
        if jobs.is_null() {
            value.as_object_mut().unwrap().remove("jobs");
        } else {
            value["jobs"] = jobs;
        }
        let record: Instance = serde_json::from_value(value).unwrap();
        assert!(
            profile_problem(&record).is_some(),
            "{:?}",
            record.capabilities
        );
    }

    // Its claims: the store's names, its two queues, its key slot and the account's store.
    let slot = data_store::b2_slot(&a);
    assert_eq!(slot, "DATA_B2_TENANT_A_DATA");
    assert_eq!(tenant_backup_slot(&a).as_deref(), Some(slot.as_str()));
    let claimed: Vec<(Kind, String)> = resources(&a).into_iter().map(|r| (r.kind, r.id)).collect();
    let mut expected = vec![
        (Kind::Worker, "tenant-a-data".to_string()),
        (Kind::Bucket, "tenant-a-data".into()),
        (Kind::Bucket, "tenant-a-jobs-audit".into()),
        (Kind::Database, "tenant-a-data".into()),
        (Kind::Database, "tenant-a-data-catalog".into()),
        (Kind::Queue, "tenant-a-data-backup".into()),
        (Kind::Queue, "tenant-a-data-backup-dlq".into()),
        (Kind::SecretsStore, STORE.into()),
        (Kind::Secret, slot.clone()),
    ];
    expected.sort();
    assert_eq!(claimed, expected);

    // The incumbent has a backup of its own; its claims and steps are as before.
    let mut value = serde_json::to_value(tenant(
        "incumbent-a",
        &account,
        "incumbent-a",
        "incumbent-a-site",
        "incumbent-a.example.test",
    ))
    .unwrap();
    value["data"] = json!({"placement": "own_worker", "multipart_mint": true,
        "backup": {"bucket": "example-backup-bucket", "endpoint": "https://s3.ca-east-006.backblazeb2.com",
            "region": "ca-east-006"}});
    value["jobs"] = json!({"audit_bucket": "incumbent-a-jobs-audit"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let fingerprint = "b".repeat(64);
    let owned = Ledger {
        workers: vec![
            ("incumbent-a".into(), "site".into()),
            ("incumbent-a-data".into(), "data".into()),
        ],
        buckets: vec!["incumbent-a-site".into(), "incumbent-a-data".into()],
        databases: vec!["incumbent-a-data".into()],
        domains: vec!["incumbent-a.example.test".into()],
        queues: vec![
            "incumbent-a-data-backup".into(),
            "incumbent-a-data-backup-dlq".into(),
        ],
        multipart: Some(Minted {
            token: "9".repeat(32),
            name: "incumbent-a-token".into(),
            bucket: "incumbent-a-data".into(),
            slot: data_publisher::slot_for("incumbent-a", &fingerprint),
            fingerprint,
            minted_ms: 1,
            expires_ms: 2,
        }),
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&incumbent, &owned, None).unwrap();
    assert_eq!(tenant_backup_slot(&incumbent), None);
    assert!(secret_resources(&incumbent).is_empty());
    let incumbent_consumer = data_step(json!({"step": "configure_backup_consumer",
        "queue": "incumbent-a-data-backup", "worker": "incumbent-a-data",
        "dead_letter": "incumbent-a-data-backup-dlq"}));
    assert!(
        group
            .prepare(&incumbent, std::slice::from_ref(&incumbent_consumer))
            .is_ok()
    );
    group.admit("tenant-a", group.revision).unwrap();
    group.admit("tenant-b", group.revision).unwrap();

    // The whole backup plan passes for the tenant, and its apply reserves its own names.
    let steps = backup_steps(&a);
    let proof = group.prepare(&a, &steps).unwrap();
    group.reserve(&a, &proof, "a-apply").unwrap();
    assert!(group.finish("a-apply"));
    assert!(
        resources(&a)
            .iter()
            .filter(|r| r.kind != Kind::SecretsStore)
            .all(|r| group.owner(r).is_some_and(|c| c.owner == "tenant-a"))
    );
    // Its key slot is its own to write; the sibling's and the incumbent's are not.
    assert!(group.permits_secret(&a, &slot));
    assert!(!group.permits_secret(&b, &slot));
    assert!(!group.permits_secret(&a, &data_store::b2_slot(&b)));
    assert!(!group.permits_secret(&a, &data_store::b2_slot(&incumbent)));
    // The incumbent never reaches the tenant's queues.
    let reach = data_step(json!({"step": "configure_backup_consumer",
        "queue": "tenant-a-data-backup", "worker": "incumbent-a-data",
        "dead_letter": "tenant-a-data-backup-dlq"}));
    assert!(group.prepare(&incumbent, &[reach]).is_err());
    assert!(group.prepare(&incumbent, &[incumbent_consumer]).is_ok());

    // Every step naming a sibling's or the incumbent's resource, or outside the record, is
    // refused.
    let upload = serde_json::to_value(&steps[2]).unwrap();
    for (path, field) in [
        ("/backup", json!("example-source-bucket")),
        ("/backup", json!(null)),
        ("/name", json!("tenant-b-data")),
    ] {
        let crafted = with_field(upload.clone(), path, field);
        assert!(group.prepare(&a, &[crafted]).is_err(), "{path}");
    }
    for step in [
        json!({"step": "create_queue", "name": "tenant-b-data-backup"}),
        json!({"step": "create_queue", "name": "incumbent-a-data-backup"}),
        json!({"step": "create_queue", "name": "tenant-a-data-other"}),
        json!({"step": "create_queue", "name": "tenant-a-data-backup",
            "consumer": "tenant-b-data"}),
        json!({"step": "create_queue", "name": "tenant-a-data-backup-dlq",
            "consumer": "tenant-a-data"}),
        json!({"step": "configure_backup_consumer", "queue": "tenant-b-data-backup",
            "worker": "tenant-a-data", "dead_letter": "tenant-a-data-backup-dlq"}),
        json!({"step": "configure_backup_consumer", "queue": "tenant-a-data-backup",
            "worker": "tenant-b-data", "dead_letter": "tenant-a-data-backup-dlq"}),
        json!({"step": "configure_backup_consumer", "queue": "tenant-a-data-backup",
            "worker": "tenant-a-data", "dead_letter": "incumbent-a-data-backup-dlq"}),
        json!({"step": "add_bucket_notification", "bucket": "incumbent-a-data",
            "queue": "tenant-a-data-backup"}),
        json!({"step": "add_bucket_notification", "bucket": "tenant-a-data",
            "queue": "tenant-b-data-backup"}),
        json!({"step": "queue_backup_inventory", "queue": "tenant-b-data-backup",
            "generation": data_plan::backup_generation(&a).unwrap()}),
        json!({"step": "queue_backup_inventory", "queue": "tenant-a-data-backup",
            "generation": data_plan::backup_generation(&b).unwrap()}),
    ] {
        assert!(
            group.prepare(&a, &[data_step(step.clone())]).is_err(),
            "{step}"
        );
    }
    // A tenant without a backup in its record writes none.
    let mut plain = serde_json::to_value(&b).unwrap();
    plain["data"].as_object_mut().unwrap().remove("backup");
    let plain: Instance = serde_json::from_value(plain).unwrap();
    assert!(resources(&plain).iter().all(|r| r.kind != Kind::Queue));
    assert!(group.prepare(&plain, &backup_steps(&b)[..2]).is_err());
    assert!(group.prepare(&plain, &backup_steps(&b)[2..3]).is_err());

    // A name a sibling already holds is refused at the reservation.
    let mut taken = group.clone();
    taken.claims.push(Claim {
        resource: Resource {
            kind: Kind::Queue,
            id: "tenant-b-data-backup".into(),
        },
        owner: "tenant-a".into(),
        provider_id: None,
    });
    assert!(
        taken
            .prepare(&b, &[])
            .unwrap_err()
            .contains("reserved by instance tenant-a")
    );
    assert!(group.prepare(&b, &backup_steps(&b)).is_ok());

    // An existing queue the tenant did not create is a conflict, never adopted.
    let seen = data_plan::SeenData {
        bucket_exists: true,
        database: Some("db".into()),
        artifact: Some("artifact".into()),
        queues: vec!["tenant-b-data-backup".into()],
        backup_key: true,
        ..data_plan::SeenData::default()
    };
    let kept = Ledger {
        buckets: vec!["tenant-b-data".into()],
        databases: vec!["tenant-b-data".into()],
        ..Ledger::default()
    };
    let parts = data_plan::data_parts(&b, &seen, &kept, None);
    assert!(parts.store.iter().any(|step| matches!(step,
        Step::Conflict { name, .. } if name == "tenant-b-data-backup")));
    // A queue another Worker consumes is a conflict too.
    let seen = data_plan::SeenData {
        backup_consumers: vec!["tenant-a-data".into()],
        ..seen
    };
    let parts = data_plan::data_parts(&b, &seen, &kept, None);
    assert!(parts.rest.iter().any(|step| matches!(step,
        Step::Conflict { what, .. } if what == "backup queue")));
}

/// The backup key is checked with Backblaze's own answer as the Data Worker checks it: the
/// approved endpoint, the one bucket, and only the backup writer's capabilities.
#[test]
fn backup_key_checks_need_the_exact_backup_scope() {
    use pigeon_capabilities::cards::{Check, Status};
    use pigeon_capabilities::data_store::Backup;
    use pigeon_capabilities::ingest::backup_key::key_checks;

    let backup = Backup {
        bucket: "example-backup-bucket".into(),
        endpoint: "https://s3.ca-east-006.backblazeb2.com".into(),
        region: "ca-east-006".into(),
    };
    let answer = |bucket: &str, url: &str, caps: &[&str]| {
        json!({"apiInfo": {"storageApi": {"s3ApiUrl": url, "allowed": {
            "buckets": [{"id": "x", "name": bucket}], "namePrefix": null,
            "capabilities": caps}}}})
        .to_string()
    };
    let good = [
        "listBuckets",
        "listFiles",
        "readBuckets",
        "readFiles",
        "writeFiles",
        "readBucketRetentions",
        "readFileRetentions",
    ];
    let ok = |checks: Vec<Check>| checks.iter().all(|c| c.status == Status::Ok);
    let endpoint = backup.endpoint.clone();
    assert!(ok(key_checks(
        200,
        &answer("example-backup-bucket", &endpoint, &good),
        &backup
    )));
    for extra in ["deleteFiles", "writeFileRetentions", "bypassGovernance"] {
        let mut wider = good.to_vec();
        wider.push(extra);
        assert!(
            !ok(key_checks(
                200,
                &answer("example-backup-bucket", &endpoint, &wider),
                &backup
            )),
            "{extra}"
        );
    }
    assert!(!ok(key_checks(
        200,
        &answer("example-source-bucket", &endpoint, &good),
        &backup
    )));
    assert!(!ok(key_checks(
        200,
        &answer(
            "example-backup-bucket",
            "https://s3.us-west-004.backblazeb2.com",
            &good
        ),
        &backup
    )));
    assert!(!ok(key_checks(
        200,
        &answer("example-backup-bucket", &endpoint, &good[1..]),
        &backup
    )));
    assert!(!ok(key_checks(401, "{\"code\":\"unauthorized\"}", &backup)));
}

#[test]
fn tenant_zone_reservation_rechecks_conflicts_and_exact_inventory_revision() {
    use pigeon_capabilities::instances::tenancy::Group;

    let account = "00000000000000000000000000000001";
    let zone_id = "00000000000000000000000000000002";
    let zone = "example.test";
    let mut owner = shared(tenant(
        "tenant-a",
        account,
        "tenant-a",
        "example-source-bucket",
        zone,
    ));
    owner.zones = vec![zone.into()];
    let mut sibling = shared(tenant(
        "home-a",
        account,
        "home-a",
        "example-backup-bucket",
        "www.example.test",
    ));
    sibling.zones = vec![zone.into()];

    let mut group = Group::new(account.into());
    assert!(group.check_tenant_zone(&owner, zone, zone_id, 0).is_err());
    group.admit(&owner.id, group.revision).unwrap();
    group.admit(&sibling.id, group.revision).unwrap();
    let reviewed = group.revision;
    let mut unlisted = owner.clone();
    unlisted.zones.clear();
    assert!(
        group
            .check_tenant_zone(&unlisted, zone, zone_id, reviewed)
            .unwrap_err()
            .contains("listed")
    );

    let mut before = group.clone();
    let steps = initial_plan(&sibling, account, "www.example.test");
    let sibling_proof = group.prepare(&sibling, &steps).unwrap();
    group.reserve(&sibling, &sibling_proof, "apply").unwrap();
    assert!(group.finish("apply"));
    assert!(
        group
            .reserve_tenant_zone(&owner, zone, zone_id, reviewed)
            .unwrap_err()
            .contains("changed")
    );
    assert!(
        group
            .reserve_tenant_zone(&owner, zone, zone_id, group.revision)
            .unwrap_err()
            .contains("www.example.test")
    );
    assert_eq!(group.tenant_zone(&owner.id, zone), None);

    before
        .reserve_tenant_zone(&owner, zone, zone_id, reviewed)
        .unwrap();
    assert_eq!(before.tenant_zone(&owner.id, zone), Some(zone_id));
    assert!(before.reserve(&sibling, &sibling_proof, "apply").is_err());
    assert!(
        before
            .prepare(&sibling, &steps)
            .unwrap_err()
            .contains("tenant-a")
    );
    assert!(
        before
            .reserve_tenant_zone(&sibling, zone, zone_id, before.revision)
            .unwrap_err()
            .contains("tenant-a")
    );
}

#[test]
fn tenant_zone_ownership_cannot_overlap_a_reserved_incumbent_zone() {
    use pigeon_capabilities::instances::tenancy::Group;

    let account = "00000000000000000000000000000001";
    let zone_id = "00000000000000000000000000000002";
    let zone = "example.test";
    let incumbent = tenant(
        "incumbent-a",
        account,
        "incumbent-a",
        "example-source-bucket",
        zone,
    );
    let ledger = Ledger {
        workers: vec![("incumbent-a".into(), "current".into())],
        buckets: vec!["example-source-bucket".into()],
        domains: vec![zone.into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&incumbent, &ledger, None).unwrap();
    let footprint = group.incumbent.as_mut().unwrap();
    footprint.zones.insert(zone_id.into());
    footprint.zone_names.insert(zone.into());

    let mut record = shared(tenant(
        "tenant-a",
        account,
        "tenant-a",
        "example-backup-bucket",
        zone,
    ));
    record.zones = vec![zone.into()];
    group.admit(&record.id, group.revision).unwrap();
    assert!(
        group
            .reserve_tenant_zone(&record, zone, zone_id, group.revision)
            .unwrap_err()
            .contains("incumbent-a")
    );
}

#[test]
fn tenant_zone_action_passkey_binds_exact_review_evidence() {
    use pigeon_capabilities::console::write::{Policy, action, digest};

    let action = action("shared-sites-zone-own").unwrap();
    assert_eq!(action.policy, Policy::Passkey);
    let evidence = json!({
        "instance":"tenant-a", "account":"00000000000000000000000000000001",
        "zone":"example.test", "zone_id":"00000000000000000000000000000002",
        "version":7, "linked_ms":100, "revision":11,
    });
    let target = action.target(&evidence).unwrap();
    let initial = digest(action, "admin", &target, &json!(null), None);
    for (key, value) in [
        ("version", json!(8)),
        ("linked_ms", json!(101)),
        ("revision", json!(12)),
        ("zone_id", json!("00000000000000000000000000000003")),
    ] {
        let mut changed = evidence.clone();
        changed[key] = value;
        let changed = action.target(&changed).unwrap();
        assert_ne!(
            digest(action, "admin", &changed, &json!(null), None),
            initial
        );
    }
}

#[test]
fn instance_plan_fingerprint_distinguishes_changes_from_observation_order() {
    let account = "a".repeat(32);
    let record = tenant("a", &account, "worker-a", "bucket-a", "a.shared.example");
    let unchanged = |name: &str| Step::Ok {
        what: "DNS record".into(),
        name: name.into(),
    };
    let change = |name: &str| Step::EnableWorkersDev { name: name.into() };
    let approved = [
        unchanged("mx.example.test"),
        change("worker-a"),
        unchanged("spf.example.test"),
        change("worker-b"),
    ];
    let reordered = [
        unchanged("spf.example.test"),
        unchanged("mx.example.test"),
        change("worker-a"),
        change("worker-b"),
    ];
    let fingerprint = plan::stable_digest(&record, &account, &approved);
    assert_ne!(
        plan::digest(&record, &account, &approved),
        plan::digest(&record, &account, &reordered)
    );
    assert_eq!(
        plan::stable_digest(&record, &account, &reordered),
        fingerprint
    );
    let mut changed = reordered;
    changed.swap(2, 3);
    assert_ne!(
        plan::stable_digest(&record, &account, &changed),
        fingerprint
    );
    changed.swap(2, 3);
    changed[1] = unchanged("changed.example.test");
    assert_ne!(
        plan::stable_digest(&record, &account, &changed),
        fingerprint
    );
}

#[test]
fn instance_plan_approval_survives_a_reservation_without_ownership_changes() {
    use pigeon_capabilities::instances::tenancy::{self, Group, Reviewed};

    let account = "a".repeat(32);
    let record = shared(tenant(
        "a",
        &account,
        "worker-a",
        "bucket-a",
        "a.shared.example",
    ));
    let mut inventory = Group::new(account.clone());
    inventory.admit(&record.id, inventory.revision).unwrap();
    let steps = initial_plan(&record, &account, "a.shared.example");
    // The first reservation creates the known claims. A later no-op reservation keeps them.
    let first = inventory.prepare(&record, &steps).unwrap();
    inventory.reserve(&record, &first, "initial").unwrap();
    assert!(inventory.finish("initial"));
    let prior = inventory.prepare(&record, &steps).unwrap();
    let base = plan::stable_digest(&record, &account, &steps);
    let initial = Reviewed::new(&inventory, prior.clone(), 1);
    inventory.reserve(&record, &prior, "concurrent").unwrap();
    assert!(inventory.finish("concurrent"));
    let latest = inventory.prepare(&record, &steps).unwrap();
    let refreshed = Reviewed::new(&inventory, latest.clone(), 1);
    assert_ne!(
        tenancy::digest(&base, &initial),
        tenancy::digest(&base, &refreshed)
    );
    assert_eq!(
        tenancy::stable_digest(&base, &initial),
        tenancy::stable_digest(&base, &refreshed)
    );
    assert!(inventory.reserve(&record, &prior, "stale").is_err());
    let different_link = Reviewed::new(&inventory, latest.clone(), 2);
    assert_ne!(
        tenancy::stable_digest(&base, &initial),
        tenancy::stable_digest(&base, &different_link)
    );
    inventory.admit("tenant-b", inventory.revision).unwrap();
    let changed = Reviewed::new(&inventory, inventory.prepare(&record, &steps).unwrap(), 1);
    assert_ne!(
        tenancy::stable_digest(&base, &initial),
        tenancy::stable_digest(&base, &changed)
    );
}

// ---- retiring a Shared Sites tenant (docs/plans/shared-sites-accounts.md, "Retiring a tenant") ----

/// The account for the retire scenarios: incumbent-a converted in place, tenant-b admitted and
/// built (its Worker, bucket and custom domain reserved), tenant-a admitted. Answers the group
/// and the records of incumbent-a and tenant-b.
fn retire_account(
    account: &str,
) -> (
    pigeon_capabilities::instances::tenancy::Group,
    Instance,
    Instance,
) {
    use pigeon_capabilities::instances::tenancy::Group;
    let incumbent = tenant(
        "incumbent-a",
        account,
        "incumbent-a",
        "incumbent-a-site",
        "incumbent-a.example.test",
    );
    let ledger = Ledger {
        workers: vec![("incumbent-a".into(), "current".into())],
        buckets: vec!["incumbent-a-site".into()],
        domains: vec!["incumbent-a.example.test".into()],
        ..Ledger::default()
    };
    let mut group = Group::with_incumbent(&incumbent, &ledger, None).unwrap();
    let b = shared(tenant(
        "tenant-b",
        account,
        "tenant-b",
        "tenant-b-site",
        "b.example.test",
    ));
    group.admit("tenant-b", group.revision).unwrap();
    group.admit("tenant-a", group.revision).unwrap();
    let proof = group
        .prepare(&b, &initial_plan(&b, account, "b.example.test"))
        .unwrap();
    group.reserve(&b, &proof, "b-apply").unwrap();
    assert!(group.record_domain("tenant-b", "b-apply", "b.example.test", "att-b"));
    assert!(group.finish("b-apply"));
    (group, incumbent, b)
}

/// tenant-a admitted, linked and never built: record version 1, no Worker, site, zone, Data,
/// mail or Jobs.
fn empty_tenant(account: &str) -> Instance {
    shared(
        serde_json::from_value(json!({
            "id": "tenant-a", "title": "tenant-a",
            "account": {"kind": "linked", "account_id": account},
            "version": 1
        }))
        .unwrap(),
    )
}

fn retire_tag(step: &pigeon_capabilities::instances::tenancy::retiring::Step) -> String {
    serde_json::to_value(step).unwrap()["step"]
        .as_str()
        .unwrap()
        .to_string()
}

fn retire_removing(
    steps: &[pigeon_capabilities::instances::tenancy::retiring::Step],
) -> Vec<String> {
    steps
        .iter()
        .filter(|s| s.removes())
        .map(retire_tag)
        .collect()
}

/// tenant-a linked by person-a beside tenant-b's link by person-b.
fn linked_seen() -> pigeon_capabilities::instances::tenancy::retiring::Seen {
    use pigeon_capabilities::instances::tenancy::retiring::{Seen, SiblingLink};
    Seen {
        linked: true,
        linked_by_id: Some("person-a".into()),
        sibling_links: vec![SiblingLink {
            instance: "tenant-b".into(),
            linked_by_id: Some("person-b".into()),
        }],
        ..Seen::default()
    }
}

/// The group after tenant-a's entries are dropped, as `retire_tenant` must leave it: every
/// other byte the same, the revision one on.
fn without_tenant_a(before: &pigeon_capabilities::instances::tenancy::Group) -> serde_json::Value {
    let mut expected = before.clone();
    expected.revision += 1;
    expected.members.remove("tenant-a");
    expected.claims.retain(|c| c.owner != "tenant-a");
    expected.tenant_zones.retain(|z| z.instance != "tenant-a");
    serde_json::to_value(&expected).unwrap()
}

/// An empty tenant (admitted, linked, never built) retires with state steps only, in order:
/// its reservations and admission, its per-instance keys, its link, its record. No provider is
/// read or written, so an expired access token never matters. tenant-b and incumbent-a are
/// byte-identical afterwards.
#[test]
fn shared_tenant_retire_empty_tenant_plans_state_steps_only() {
    use pigeon_capabilities::instances::tenancy::retiring::{
        Journal, Step, describe, digest, needs_provider, plan,
    };

    let account = "a".repeat(32);
    let (group, incumbent, b) = retire_account(&account);
    let a = empty_tenant(&account);
    let others = [b.clone(), incumbent.clone()];
    let ledger = Ledger::default();
    assert!(!needs_provider("tenant-a", Some(&group), &ledger));

    let seen = linked_seen();
    let steps = plan(&a, Some(&group), &ledger, &seen, &others, false);
    println!("empty tenant retire plan:");
    for line in describe(&steps) {
        println!("  {}", line.as_str().unwrap());
    }
    assert!(!steps.iter().any(Step::stops));
    assert!(!steps.iter().any(Step::in_linked_account));
    assert_eq!(
        retire_removing(&steps),
        [
            "release_tenancy",
            "forget_keys",
            "revoke_link",
            "remove_record"
        ]
    );
    assert!(steps.iter().any(|s| matches!(s,
        Step::ReleaseTenancy { admitted: true, claims, revision, .. }
            if claims.is_empty() && *revision == group.revision)));
    assert!(steps.iter().any(|s| matches!(s,
        Step::ForgetKeys { keys } if keys.contains(&"ledger:tenant-a".to_string())
            && keys.contains(&"ingest:runs:tenant-a".to_string())
            && keys.contains(&"data_url:tenant-a".to_string())
            && keys.contains(&"data_key:tenant-a".to_string()))));
    // The account itself is kept and listed.
    assert!(steps.iter().any(|s| matches!(s,
        Step::Keep { what, name, .. } if what == "account" && *name == account)));

    // The journal holds the four steps and never needs the account: no access token is
    // refreshed or used, so one that expired does not matter.
    let mut j = Journal::new("tenant-a", Some(&account), "caller", &steps);
    assert_eq!(j.steps.len(), 4);
    assert!(!j.needs_account());

    // The apply: the release drops tenant-a's entries only.
    let mut after = group.clone();
    while let Some(i) = j.next() {
        if let Step::ReleaseTenancy { revision, .. } = &j.steps[i] {
            assert_eq!(after.retire_tenant("tenant-a", *revision), Ok(true));
        }
        j.finish(i);
    }
    assert!(j.complete());
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        without_tenant_a(&group)
    );
    assert!(!after.members.contains("tenant-a"));
    assert_eq!(after.incumbent, group.incumbent);
    let b_claims = |g: &pigeon_capabilities::instances::tenancy::Group| {
        serde_json::to_string(
            &g.claims
                .iter()
                .filter(|c| c.owner == "tenant-b")
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(b_claims(&after), b_claims(&group));
    assert!(after.members.contains("tenant-b"));
    // tenant-b can still plan and reserve as before.
    assert!(
        after
            .prepare(&b, &initial_plan(&b, &account, "b.example.test"))
            .is_ok()
    );
    // A resumed release finds nothing left: it is done, and nothing moves.
    let again = after.clone();
    assert_eq!(after.retire_tenant("tenant-a", group.revision), Ok(false));
    assert_eq!(after, again);

    // An expired access token changes nothing in the plan: the same steps, the same digest.
    let expired = plan(&a, Some(&group), &ledger, &linked_seen(), &others, false);
    assert_eq!(
        digest(&a, Some(&account), Some(group.revision), &expired),
        digest(&a, Some(&account), Some(group.revision), &steps)
    );
    // Without a link, an empty tenant still retires: nothing to revoke.
    let unlinked = plan(
        &a,
        Some(&group),
        &ledger,
        &Default::default(),
        &others,
        false,
    );
    assert_eq!(
        retire_removing(&unlinked),
        ["release_tenancy", "forget_keys", "remove_record"]
    );
    // keep_link keeps it.
    assert!(
        !plan(&a, Some(&group), &ledger, &seen, &others, true)
            .iter()
            .any(|s| matches!(s, Step::RevokeLink | Step::ForgetLink { .. }))
    );
    // A sibling linked by the same person may share the grant: forget the link, keep it.
    let mut same = linked_seen();
    same.sibling_links[0].linked_by_id = Some("person-a".into());
    assert!(
        plan(&a, Some(&group), &ledger, &same, &others, false)
            .iter()
            .any(|s| matches!(s, Step::ForgetLink { shared_with } if shared_with == &["tenant-b"]))
    );
}

/// tenant-a with a Worker, a site bucket and a Data store, each reserved to it and made by
/// pigeon (its ledger's receipts): deleted in order, the bucket emptied first, each step naming
/// its proof; tenant-b and incumbent-a untouched. A run that fails part way resumes at the
/// failed step.
#[test]
fn shared_tenant_retire_removes_owned_resources_by_receipt() {
    use pigeon_capabilities::instances::retire::{SeenBucket, SeenWorker};
    use pigeon_capabilities::instances::tenancy::retiring::{
        Journal, SeenAttachment, SeenNamed, Step, describe, needs_provider, plan,
    };
    use pigeon_capabilities::instances::tenancy::{Claim, Kind, Resource};

    let account = "a".repeat(32);
    let (mut group, incumbent, b) = retire_account(&account);
    let a = shared(tenant(
        "tenant-a",
        &account,
        "tenant-a",
        "tenant-a-site",
        "a.example.test",
    ));
    let proof = group
        .prepare(&a, &initial_plan(&a, &account, "a.example.test"))
        .unwrap();
    group.reserve(&a, &proof, "a-apply").unwrap();
    assert!(group.record_domain("tenant-a", "a-apply", "a.example.test", "att-a"));
    assert!(group.finish("a-apply"));
    for (kind, id) in [
        (Kind::Worker, "tenant-a-data"),
        (Kind::Bucket, "tenant-a-data"),
        (Kind::Database, "tenant-a-data"),
        (Kind::Database, "tenant-a-data-catalog"),
    ] {
        group.claims.push(Claim {
            resource: Resource {
                kind,
                id: id.into(),
            },
            owner: "tenant-a".into(),
            provider_id: None,
        });
    }
    let ledger = Ledger {
        workers: vec![
            ("tenant-a".into(), "m".into()),
            ("tenant-a-data".into(), "d".into()),
        ],
        buckets: vec!["tenant-a-site".into(), "tenant-a-data".into()],
        databases: vec!["tenant-a-data".into(), "tenant-a-data-catalog".into()],
        domains: vec!["a.example.test".into()],
        ..Ledger::default()
    };
    assert!(needs_provider("tenant-a", Some(&group), &ledger));
    let worker = |name: &str, dev| SeenWorker {
        name: name.into(),
        exists: true,
        workers_dev: Some(dev),
    };
    let bucket = |name: &str, objects| SeenBucket {
        name: name.into(),
        jurisdiction: None,
        exists: true,
        objects,
        more: false,
    };
    let mut seen = linked_seen();
    seen.provider_read = true;
    seen.workers = vec![worker("tenant-a", true), worker("tenant-a-data", false)];
    seen.buckets = vec![bucket("tenant-a-site", 3), bucket("tenant-a-data", 0)];
    seen.databases = vec![
        SeenNamed {
            name: "tenant-a-data".into(),
            id: Some("d1-main".into()),
        },
        SeenNamed {
            name: "tenant-a-data-catalog".into(),
            id: Some("d1-catalog".into()),
        },
    ];
    seen.domains = vec![SeenAttachment {
        hostname: "a.example.test".into(),
        service: Some("tenant-a".into()),
        provider_id: Some("att-a".into()),
    }];
    let others = [b.clone(), incumbent.clone()];
    let steps = plan(&a, Some(&group), &ledger, &seen, &others, false);
    println!("owned resources retire plan:");
    for line in describe(&steps) {
        println!("  {}", line.as_str().unwrap());
    }
    assert!(!steps.iter().any(Step::stops), "{:?}", describe(&steps));
    assert_eq!(
        retire_removing(&steps),
        [
            "detach_domain",
            "disable_workers_dev",
            "delete_worker",
            "delete_worker",
            "empty_bucket",
            "delete_bucket",
            "delete_bucket",
            "delete_database",
            "delete_database",
            "release_tenancy",
            "forget_keys",
            "revoke_link",
            "remove_record",
        ]
    );
    // Every provider step names its claim and its receipt.
    for s in steps.iter().filter(|s| s.in_linked_account()) {
        let line = describe(std::slice::from_ref(s))[0]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            line.contains("claim:") && line.contains("receipt:"),
            "{line}"
        );
    }
    assert!(steps.iter().any(|s| matches!(s,
        Step::DetachDomain { proof, .. } if proof.contains("attachment id att-a"))));

    // The run fails at a bucket once, then resumes at that step.
    let mut j = Journal::new("tenant-a", Some(&account), "caller", &steps);
    assert!(j.needs_account());
    let mut after = group.clone();
    let mut ran = Vec::new();
    let mut fail_once = true;
    let mut run = |j: &mut Journal, after: &mut pigeon_capabilities::instances::tenancy::Group| {
        while let Some(i) = j.next() {
            let step = j.steps[i].clone();
            if matches!(step, Step::DeleteBucket { .. }) && fail_once {
                fail_once = false;
                j.fail(i, "bucket not empty");
                return false;
            }
            if let Step::ReleaseTenancy { revision, .. } = &step {
                assert_eq!(after.retire_tenant("tenant-a", *revision), Ok(true));
            }
            ran.push(retire_tag(&step));
            j.finish(i);
        }
        true
    };
    assert!(!run(&mut j, &mut after));
    assert!(j.failed.as_deref().unwrap().contains("bucket not empty"));
    let mut j: Journal = serde_json::from_str(&serde_json::to_string(&j).unwrap()).unwrap();
    assert!(Journal::is_tenant(&serde_json::to_string(&j).unwrap()));
    assert!(run(&mut j, &mut after));
    assert!(j.complete() && j.failed.is_none() && !j.needs_account());
    assert_eq!(ran, retire_removing(&steps));
    // Siblings are untouched: every byte but tenant-a's entries and the revision.
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        without_tenant_a(&group)
    );
    assert_eq!(after.incumbent, group.incumbent);
}

/// What stops a tenant retire, and what refuses it outright.
#[test]
fn shared_tenant_retire_refusals() {
    use pigeon_capabilities::instances::retire::SeenWorker;
    use pigeon_capabilities::instances::tenancy::retiring::{
        Step, describe, digest, plan, refusal,
    };
    use pigeon_capabilities::instances::tenancy::{Active, Claim, Kind, Resource};

    let account = "a".repeat(32);
    let (group, incumbent, b) = retire_account(&account);
    let a = empty_tenant(&account);
    let others = [b.clone(), incumbent.clone()];
    let stops = |steps: &[Step]| -> Vec<String> {
        steps
            .iter()
            .filter(|s| s.stops())
            .flat_map(|s| describe(std::slice::from_ref(s)))
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    let mut refusals = Vec::new();

    // A resource tenant-a reserved that tenant-b binds.
    let mut g = group.clone();
    g.claims.push(Claim {
        resource: Resource {
            kind: Kind::Bucket,
            id: "tenant-a-site".into(),
        },
        owner: "tenant-a".into(),
        provider_id: None,
    });
    let mut binding_b = b.clone();
    binding_b.sites[0].bucket = "tenant-a-site".into();
    let s = stops(&plan(
        &a,
        Some(&g),
        &Ledger::default(),
        &linked_seen(),
        &[binding_b, incumbent.clone()],
        false,
    ));
    assert!(
        s.iter()
            .any(|l| l.contains("bound to or served for instance tenant-b")),
        "{s:?}"
    );
    refusals.extend(s);

    // A reserved name with a provider resource but no receipt.
    let mut g = group.clone();
    g.claims.push(Claim {
        resource: Resource {
            kind: Kind::Worker,
            id: "tenant-a".into(),
        },
        owner: "tenant-a".into(),
        provider_id: None,
    });
    let mut seen = linked_seen();
    seen.provider_read = true;
    seen.workers = vec![SeenWorker {
        name: "tenant-a".into(),
        exists: true,
        workers_dev: Some(false),
    }];
    let s = stops(&plan(
        &a,
        Some(&g),
        &Ledger::default(),
        &seen,
        &others,
        false,
    ));
    assert!(s.iter().any(|l| l.contains("no receipt")), "{s:?}");
    refusals.extend(s);
    // Reserved, no receipt, nothing at the provider: the reservation is simply dropped.
    seen.workers[0].exists = false;
    assert!(
        stops(&plan(
            &a,
            Some(&g),
            &Ledger::default(),
            &seen,
            &others,
            false
        ))
        .is_empty()
    );

    // Receipts for provider resources, but no link to remove them with.
    let receipted = Ledger {
        workers: vec![("tenant-a".into(), "m".into())],
        ..Ledger::default()
    };
    let s = stops(&plan(
        &a,
        Some(&g),
        &receipted,
        &Default::default(),
        &others,
        false,
    ));
    assert!(s.iter().any(|l| l.contains("link it again")), "{s:?}");
    refusals.extend(s);

    // A running ingest or publishing job.
    let mut busy = linked_seen();
    busy.unfinished = vec![
        "ingest run run-1 for tenant-a is not finished".into(),
        "a publishing job for tenant-a is not finished".into(),
    ];
    let s = stops(&plan(
        &a,
        Some(&group),
        &Ledger::default(),
        &busy,
        &others,
        false,
    ));
    assert_eq!(s.len(), 2, "{s:?}");
    refusals.extend(s);
    // A shared account apply in progress.
    let mut active = group.clone();
    active.active = Some(Active {
        instance: "tenant-b".into(),
        token: "b-apply".into(),
    });
    let s = stops(&plan(
        &a,
        Some(&active),
        &Ledger::default(),
        &linked_seen(),
        &others,
        false,
    ));
    assert!(s.iter().any(|l| l.contains("is active")), "{s:?}");
    refusals.extend(s);

    // The group revision changed between approval and apply: the digest differs, so the
    // approval is not taken, and a release at the old revision is refused.
    let steps = plan(
        &a,
        Some(&group),
        &Ledger::default(),
        &linked_seen(),
        &others,
        false,
    );
    let approved = digest(&a, Some(&account), Some(group.revision), &steps);
    let mut moved = group.clone();
    moved.admit("tenant-c", moved.revision).unwrap();
    let replanned = plan(
        &a,
        Some(&moved),
        &Ledger::default(),
        &linked_seen(),
        &others,
        false,
    );
    assert_ne!(
        approved,
        digest(&a, Some(&account), Some(moved.revision), &replanned)
    );
    let mut newer = a.clone();
    newer.version += 1;
    assert_ne!(
        approved,
        digest(&newer, Some(&account), Some(group.revision), &steps)
    );
    assert_ne!(
        approved,
        digest(&a, Some(&"b".repeat(32)), Some(group.revision), &steps)
    );
    let refused = moved
        .clone()
        .retire_tenant("tenant-a", group.revision)
        .unwrap_err();
    assert!(refused.contains("changed since the retire plan was approved"));
    refusals.push(refused);
    let mut busy_group = group.clone();
    busy_group.active = active.active.clone();
    refusals.push(
        busy_group
            .retire_tenant("tenant-a", group.revision)
            .unwrap_err(),
    );

    // The converted incumbent: still refused, pointing to its own (future) flow.
    let why = refusal(&incumbent, Some(&group)).unwrap();
    assert!(why.contains("converted incumbent"), "{why}");
    assert!(
        plan(
            &incumbent,
            Some(&group),
            &Ledger::default(),
            &linked_seen(),
            &[],
            false
        )
        .iter()
        .all(Step::stops)
    );
    refusals.push(why);
    assert!(
        group
            .clone()
            .retire_tenant("incumbent-a", group.revision)
            .is_err()
    );

    // Home: still refused.
    let mut home = incumbent.clone();
    home.account = serde_json::from_value(json!({ "kind": "home" })).unwrap();
    let why = refusal(&home, None).unwrap();
    assert!(why.contains("home instance"), "{why}");
    refusals.push(why);
    assert!(refusal(&a, Some(&group)).is_none());

    println!("tenant retire refusals:");
    for r in &refusals {
        println!("  {r}");
    }
}

/// A run as `ingest:run:{run}` keeps it: a Cloudflare Container (no VM) or a DigitalOcean
/// Droplet (`vm`), its VM not deleted. Placeholders only.
fn finished_run(run: &str, host: &str, vm: Option<&str>) -> pigeon_capabilities::ingest::RunRecord {
    serde_json::from_value(json!({
        "run": run, "instance": "tenant-a", "host": host, "source": "backblaze:tenant-a",
        "bucket": "example-source-bucket", "region": "ca-east-006", "vm": vm, "vm_deleted": false,
        "approval": "a1", "commit": "0000000000000000000000000000000000000001",
        "dry_run": false, "started_ms": 1_000,
    }))
    .unwrap()
}

/// What makes an ingest run finished, the one rule the dehydrate freeze and the tenant retire
/// plan share (`ingest::unfinished_runs`): a Container run's stored terminal or ended Jobs
/// state, a sharded parent's shards, a VM run's deleted VM. And `data_ingest_stop` on an ended
/// Container run marks its record (`ingest::mark_ended`).
#[test]
fn finished_container_runs_do_not_block_a_freeze_or_a_retire() {
    use pigeon_capabilities::data_store;
    use pigeon_capabilities::ingest::{RunRecord, mark_ended, unfinished_runs};
    use pigeon_capabilities::instances::tenancy::retiring::{Step, describe, plan};
    use pigeon_capabilities::jobs::{Ended, IngestFacts};

    let hour = 3_600_000;
    let now = 100 * hour;
    let ended = |outcome: &str| {
        Some(Ended {
            outcome: outcome.into(),
            finished_ms: Some(now - hour),
            counters: None,
        })
    };
    // A managed Container run before its deadline, so only its terminal ends it.
    let managed = |terminal: Option<Ended>| IngestFacts {
        managed: true,
        deadline_ms: Some(now + hour),
        terminal,
        ..Default::default()
    };
    let shards = |parent: &str| (0..8).map(|i| format!("{parent}-s{i}")).collect::<Vec<_>>();
    let sharded =
        |parent: &str, own: Option<Ended>, shard_outcome: &dyn Fn(usize) -> &'static str| {
            let mut runs = vec![(
                finished_run(parent, "cloudflare", None),
                IngestFacts {
                    shards: shards(parent),
                    ..managed(own)
                },
            )];
            for (i, shard) in shards(parent).iter().enumerate() {
                runs.push((
                    finished_run(shard, "cloudflare", None),
                    IngestFacts {
                        parent: Some(parent.into()),
                        ..managed(ended(shard_outcome(i)))
                    },
                ));
            }
            runs
        };
    let freeze = |runs: &[(RunRecord, IngestFacts)]| {
        let work: Vec<String> = unfinished_runs(runs, now)
            .iter()
            .map(|run| format!("ingest run {run} is not finished"))
            .collect();
        data_store::dehydrate_freeze_refusal(&work)
    };
    let account = "a".repeat(32);
    let (group, incumbent, b) = retire_account(&account);
    let a = empty_tenant(&account);
    let others = [b, incumbent];
    let retire = |runs: &[(RunRecord, IngestFacts)]| -> Vec<String> {
        let mut seen = linked_seen();
        seen.unfinished = unfinished_runs(runs, now)
            .iter()
            .map(|run| format!("ingest run {run} for tenant-a is not finished"))
            .collect();
        plan(&a, Some(&group), &Ledger::default(), &seen, &others, false)
            .iter()
            .filter(|s: &&Step| s.stops())
            .flat_map(|s| describe(std::slice::from_ref(s)))
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };

    // Finished Container runs: a stored terminal on the parent and its eight shards, every
    // record still `vm_deleted: false`.
    let done = sharded("run-a", ended("succeeded"), &|_| "succeeded");
    assert!(done.iter().all(|(r, _)| !r.vm_deleted));
    assert_eq!(unfinished_runs(&done, now), Vec::<String>::new());
    assert_eq!(freeze(&done), None);
    assert_eq!(retire(&done), Vec::<String>::new());

    // Mixed outcomes: a parent that failed overall, with or without its own terminal yet,
    // whose shards all have theirs.
    let mixed = |i: usize| {
        if i.is_multiple_of(3) {
            "failed"
        } else {
            "succeeded"
        }
    };
    for own in [ended("failed"), None] {
        let runs = sharded("run-b", own, &mixed);
        assert_eq!(unfinished_runs(&runs, now), Vec::<String>::new());
        assert_eq!(freeze(&runs), None);
        assert_eq!(retire(&runs), Vec::<String>::new());
    }

    // A parent whose last shard has no terminal yet still blocks, and so does that shard.
    let mut partial = sharded("run-p", None, &|_| "succeeded");
    partial[8].1.terminal = None;
    assert_eq!(unfinished_runs(&partial, now), vec!["run-p", "run-p-s7"]);

    // A running Container run, before its deadline: blocks both, named.
    let running: pigeon_ingest::manifest::Status = serde_json::from_value(json!({
        "run": "run-c", "state": "running", "dry_run": false,
        "counters": {"listed": 10, "listed_bytes": 100, "files": 4, "members": 0,
            "bytes_read": 40, "uploaded": 2, "uploaded_bytes": 20, "would_upload": 0,
            "would_upload_bytes": 0, "duplicates": 2, "duplicate_bytes": 20, "conflicts": 0,
            "failed": 0, "skipped": 0, "archives_opened": 0, "archives_not_opened": 0},
        "started_ms": 1_000, "updated_ms": 2_000, "read_rate": 1.0, "eta_s": null,
        "last_error": null,
    }))
    .unwrap();
    let mut runs = done.clone();
    runs.push((
        finished_run("run-c", "cloudflare", None),
        IngestFacts {
            status: Some(running),
            ..managed(None)
        },
    ));
    assert_eq!(unfinished_runs(&runs, now), vec!["run-c"]);
    let why = freeze(&runs).unwrap();
    assert!(why.contains("ingest run run-c is not finished"), "{why}");
    assert!(!why.contains("run-a"), "{why}");
    let stops = retire(&runs);
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert!(
        stops[0].contains("ingest run run-c for tenant-a is not finished"),
        "{stops:?}"
    );
    // The same run once past its deadline reads as gone in Jobs: finished.
    let gone = IngestFacts {
        deadline_ms: Some(now - 2 * hour),
        ..runs[9].1.clone()
    };
    assert_eq!(
        unfinished_runs(&[(runs[9].0.clone(), gone)], now),
        Vec::<String>::new()
    );

    // A DigitalOcean run whose Droplet is not deleted still blocks, whatever its documents say;
    // once deleted, it does not.
    let mut droplet = finished_run("run-d", "digitalocean", Some("123"));
    let facts = IngestFacts {
        terminal: ended("succeeded"),
        ..Default::default()
    };
    let runs = vec![(droplet.clone(), facts.clone())];
    assert_eq!(unfinished_runs(&runs, now), vec!["run-d"]);
    assert!(
        freeze(&runs)
            .unwrap()
            .contains("ingest run run-d is not finished")
    );
    assert_eq!(retire(&runs).len(), 1);
    droplet.vm_deleted = true;
    assert_eq!(
        unfinished_runs(&[(droplet, facts)], now),
        Vec::<String>::new()
    );

    // `data_ingest_stop` on an ended Container run: the record is marked and must be saved,
    // the answer keeps `ended` and says so; a second stop answers as before.
    let mut rec = finished_run("run-a", "cloudflare", None);
    let answer = json!({"run": "run-a", "state": "ended", "audit_status": "stored"});
    let mut first = answer.clone();
    assert!(mark_ended(&mut rec, &mut first));
    assert!(rec.vm_deleted);
    assert_eq!(first["state"], "ended");
    assert!(first["note"].as_str().unwrap().contains("marked finished"));
    let mut second = answer.clone();
    assert!(!mark_ended(&mut rec, &mut second));
    assert_eq!(second, answer);
    // A stop that only asked the Container to cancel marks nothing.
    let mut live = finished_run("run-c", "cloudflare", None);
    let mut asked = json!({"run": "run-c", "state": "cancel_requested"});
    assert!(!mark_ended(&mut live, &mut asked));
    assert!(!live.vm_deleted);
}

/// A shared account's incumbent whose record names a Data export (docs/plans/data-export.md):
/// at its re-review it reserves the backup queues and its own export key slot, and its Data
/// Worker upload binds exactly its approved export, only on its own Worker, queues, slot and
/// Jobs audit bucket. Before the re-review, or with anything else, it is refused.
#[test]
fn incumbent_data_export_binds_only_its_reviewed_queues_slot_and_audit() {
    use pigeon_capabilities::data_store;
    use pigeon_capabilities::instances::tenancy::{
        Group, IncumbentReview, Kind, Resource, incumbent_export_slot, incumbent_resources,
        secret_resources,
    };

    let account = "1".repeat(32);
    let mut value = serde_json::to_value(tenant(
        "incumbent-a",
        &account,
        "incumbent-a",
        "incumbent-a-site",
        "incumbent-a.example.test",
    ))
    .unwrap();
    value["data"] = json!({"placement": "own_worker",
        "export": {"bucket": "example-backup-bucket",
            "endpoint": "https://s3.ca-east-006.backblazeb2.com", "region": "ca-east-006",
            "mode": "dry_run"}});
    value["jobs"] = json!({"audit_bucket": "incumbent-a-jobs-audit"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let owned = Ledger {
        workers: vec![
            ("incumbent-a".into(), "site".into()),
            ("incumbent-a-data".into(), "data".into()),
        ],
        buckets: vec!["incumbent-a-site".into(), "incumbent-a-data".into()],
        databases: vec!["incumbent-a-data".into(), "incumbent-a-data-catalog".into()],
        domains: vec!["incumbent-a.example.test".into()],
        ..Ledger::default()
    };
    let slot = data_store::export_slot(&incumbent);
    assert_eq!(incumbent_export_slot(&incumbent), Some(slot.clone()));
    // A tenant's slot only: the incumbent's own export key is reserved at its re-review.
    assert!(secret_resources(&incumbent).is_empty());
    let wanted = incumbent_resources(&incumbent);
    for resource in [
        Resource {
            kind: Kind::Queue,
            id: "incumbent-a-data-backup".to_string(),
        },
        Resource {
            kind: Kind::Queue,
            id: "incumbent-a-data-backup-dlq".to_string(),
        },
        Resource {
            kind: Kind::Secret,
            id: slot.clone(),
        },
        Resource {
            kind: Kind::Bucket,
            id: "incumbent-a-jobs-audit".to_string(),
        },
    ] {
        assert!(wanted.contains(&resource), "{}", resource.id);
    }

    let export = serde_json::to_value(data_store::export_binding(&incumbent).unwrap()).unwrap();
    let upload = json!({"step": "upload_data_worker", "name": "incumbent-a-data",
        "artifact": "a", "bucket": "incumbent-a-data", "database": "incumbent-a-data",
        "catalog": "incumbent-a-data-catalog", "export": export, "module": "m",
        "replaces": true});
    let mut group = Group::with_incumbent(&incumbent, &owned, None).unwrap();
    // Not reviewed: its queues, slot and audit bucket are not reserved yet.
    assert!(
        group
            .prepare(&incumbent, &[data_step(upload.clone())])
            .is_err()
    );
    group.incumbent.as_mut().unwrap().review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 1,
    });
    assert!(
        group
            .prepare(&incumbent, &[data_step(upload.clone())])
            .is_ok()
    );
    assert!(group.permits_secret(&incumbent, &slot));

    // Another bucket, mode or generation than the approved one, or another Worker.
    for (path, field) in [
        ("/export/bucket", json!("example-source-bucket")),
        ("/export/mode", json!("run")),
        ("/export/generation", json!("other")),
        ("/name", json!("tenant-a-data")),
    ] {
        assert!(
            group
                .prepare(&incumbent, &[with_field(upload.clone(), path, field)])
                .is_err(),
            "{path}"
        );
    }
    // A record without the export binds none.
    let mut plain = serde_json::to_value(&incumbent).unwrap();
    plain["data"].as_object_mut().unwrap().remove("export");
    let plain: Instance = serde_json::from_value(plain).unwrap();
    assert!(group.prepare(&plain, &[data_step(upload.clone())]).is_err());

    // A queue or the slot held by another instance is a conflict.
    let mut taken = group.clone();
    taken
        .claims
        .push(pigeon_capabilities::instances::tenancy::Claim {
            resource: Resource {
                kind: Kind::Secret,
                id: slot.clone(),
            },
            owner: "tenant-a".into(),
            provider_id: None,
        });
    assert!(
        taken
            .prepare(&incumbent, &[data_step(upload.clone())])
            .is_err()
    );
    assert!(!taken.permits_secret(&incumbent, &slot));
}

fn released_incumbent() -> (Instance, Ledger) {
    let account = "1".repeat(32);
    let mut value = serde_json::to_value(tenant(
        "incumbent-a",
        &account,
        "incumbent-a",
        "incumbent-a-site",
        "www.example.org",
    ))
    .unwrap();
    value["data"] = json!({"placement": "own_worker"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let ledger = Ledger {
        workers: vec![
            ("incumbent-a".into(), "site".into()),
            ("incumbent-a-data".into(), "data".into()),
        ],
        buckets: vec!["incumbent-a-site".into(), "incumbent-a-data".into()],
        databases: vec!["incumbent-a-data".into()],
        domains: vec!["www.example.org".into(), "example.test".into()],
        email_zones: vec!["example.test".into()],
        email_rules: vec![("2".repeat(32), "r".into()), ("3".repeat(32), "s".into())],
        ..Ledger::default()
    };
    (incumbent, ledger)
}

/// An instance gives up a custom domain and a mail zone its record no longer names
/// (docs/plans/tenant-zone-ownership.md): the plan deletes exactly the custom domain still
/// serving its Worker, and only forgets the mail zone; nothing the record still names, nothing
/// it does not hold, and no zone whose custom domains it keeps can be released. In a shared
/// account the incumbent's claim and reviewed zone go with them, under its own apply only.
#[test]
fn incumbent_releases_only_an_unnamed_domain_and_mail_zone() {
    use pigeon_capabilities::instances::release;
    use pigeon_capabilities::instances::tenancy::{Group, IncumbentReview, Kind, Resource};

    let (incumbent, ledger) = released_incumbent();
    let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();

    // Refused: the record still serves it, it holds no such name, or a kept domain is in the
    // zone.
    for (list, why) in [
        (names(&["www.example.org"]), "still serves"),
        (names(&["other.example.test"]), "neither"),
        (names(&["example.test", "www.example.org"]), "still serves"),
        (names(&["not a host"]), "not a host"),
    ] {
        let err = release::wanted(&incumbent, &ledger, &list).unwrap_err();
        assert!(err.contains(why), "{err}");
    }
    let mut kept_inside = ledger.clone();
    kept_inside.domains.push("mail.example.test".into());
    let err = release::wanted(&incumbent, &kept_inside, &names(&["example.test"])).unwrap_err();
    assert!(err.contains("mail.example.test"), "{err}");
    // A record that still takes the zone's mail keeps it.
    let mut mailing = serde_json::to_value(&incumbent).unwrap();
    mailing["data"]["email"] = json!({"domain": "example.test"});
    let mailing: Instance = serde_json::from_value(mailing).unwrap();
    assert!(release::wanted(&mailing, &ledger, &names(&["example.test"])).is_err());

    // The apex is both a custom domain and the mail zone: both are released.
    let wanted = release::wanted(&incumbent, &ledger, &names(&["Example.test"])).unwrap();
    let zone_id = "2".repeat(32);
    let domain_id = "4".repeat(32);
    let attached = json!({"hostname": "example.test", "service": "incumbent-a",
        "zone_id": zone_id, "id": domain_id, "environment": "production"});
    let live = release::Live {
        domains: vec![("example.test".into(), vec![attached.clone()])],
        zones: vec![("example.test".into(), zone_id.clone())],
    };
    let steps = release::steps(&ledger, &wanted, &live).unwrap();
    assert_eq!(
        serde_json::to_value(&steps).unwrap(),
        json!([
            {"step": "release_domain", "hostname": "example.test",
             "attachment": {"worker": "incumbent-a", "zone_id": zone_id,
                 "provider_id": domain_id}},
            {"step": "release_mail_zone", "zone": "example.test", "zone_id": zone_id},
        ])
    );
    assert!(steps.iter().all(Step::changes));
    // Served by another platform's Worker now: only forgotten, never deleted.
    let foreign = json!({"hostname": "example.test", "service": "elsewhere",
        "zone_id": zone_id, "id": "5".repeat(32)});
    let moved = release::Live {
        domains: vec![("example.test".into(), vec![foreign.clone()])],
        ..live.clone()
    };
    let forgotten = release::steps(&ledger, &wanted, &moved).unwrap();
    assert_eq!(
        serde_json::to_value(&forgotten[0]).unwrap(),
        json!({"step": "release_domain", "hostname": "example.test"})
    );
    // The apply deletes only the approved attachment.
    let approved = plan::Release {
        worker: "incumbent-a".into(),
        zone_id: zone_id.clone(),
        provider_id: domain_id.clone(),
    };
    assert!(release::unchanged(
        "example.test",
        Some(&approved),
        std::slice::from_ref(&attached),
        &ledger
    ));
    assert!(!release::unchanged(
        "example.test",
        Some(&approved),
        std::slice::from_ref(&foreign),
        &ledger
    ));
    assert!(!release::unchanged(
        "example.test",
        None,
        std::slice::from_ref(&attached),
        &ledger
    ));
    assert!(release::unchanged(
        "example.test",
        None,
        &[foreign],
        &ledger
    ));

    // The ledger forgets them and the zone's literal rules; a retire no longer reaches them.
    let mut after = ledger.clone();
    for step in &steps {
        plan::record(&mut after, step);
    }
    assert_eq!(after.domains, vec!["www.example.org".to_string()]);
    assert!(after.email_zones.is_empty());
    assert_eq!(after.email_rules, vec![("3".repeat(32), "s".into())]);

    // In a shared account: the reviewed incumbent's own steps pass; a tenant's never.
    let mut group = Group::with_incumbent(&incumbent, &ledger, None).unwrap();
    let owner = group.incumbent.as_mut().unwrap();
    owner.review = Some(IncumbentReview {
        linked_ms: 1,
        ledger_digest: "ledger".into(),
        evidence_digest: "evidence".into(),
        reviewed_ms: 1,
    });
    owner.zones.insert(zone_id.clone());
    assert!(group.prepare(&incumbent, &steps).is_ok());
    let wrong_zone = data_step(json!({"step": "release_mail_zone", "zone": "other.test",
        "zone_id": zone_id}));
    assert!(group.prepare(&incumbent, &[wrong_zone]).is_err());
    let foreign_worker = data_step(json!({"step": "release_domain", "hostname": "example.test",
        "attachment": {"worker": "tenant-a", "zone_id": zone_id, "provider_id": domain_id}}));
    assert!(group.prepare(&incumbent, &[foreign_worker]).is_err());
    group.admit("tenant-a", group.revision).unwrap();
    let tenant_a = tenant(
        "tenant-a",
        &"1".repeat(32),
        "tenant-a",
        "tenant-a-site",
        "tenant-a.example.test",
    );
    assert!(group.prepare(&shared(tenant_a), &steps).is_err());

    // The release goes with the incumbent's own active apply only.
    let domain = Resource {
        kind: Kind::Domain,
        id: "example.test".to_string(),
    };
    assert!(!group.release("incumbent-a", "apply", Some("example.test"), None));
    let proof = group.prepare(&incumbent, &steps).unwrap();
    group.reserve(&incumbent, &proof, "apply").unwrap();
    assert!(!group.release("tenant-a", "apply", Some("example.test"), None));
    assert!(!group.release("incumbent-a", "other", Some("example.test"), None));
    assert!(group.release("incumbent-a", "apply", Some("example.test"), None));
    assert!(group.release(
        "incumbent-a",
        "apply",
        None,
        Some(("example.test", zone_id.as_str()))
    ));
    assert!(group.finish("apply"));
    let owner = group.entry("incumbent-a").unwrap();
    assert!(!owner.resources.contains(&domain));
    assert!(!owner.zones.contains(&zone_id));
    assert!(!owner.zone_names.contains("example.test"));
    assert!(group.owner(&domain).is_none());
    // What it keeps is still its own, and its next plan still passes.
    assert!(
        group
            .owner(&Resource {
                kind: Kind::Domain,
                id: "www.example.org".to_string()
            })
            .is_some_and(|claim| claim.owner == "incumbent-a")
    );
    assert!(group.prepare(&incumbent, &[]).is_ok());
}
