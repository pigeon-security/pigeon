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
        "willow",
        &account,
        "willow",
        "willow-site",
        "willow.shared.example",
    ))
    .unwrap();
    value["data"] = json!({"placement":"own_worker", "multipart_mint":true});
    value["jobs"] = json!({"audit_bucket":"willow-private-audit"});
    let incumbent: Instance = serde_json::from_value(value).unwrap();
    let fingerprint = "a".repeat(64);
    let slot = pigeon_capabilities::instances::data_publisher::slot_for("willow", &fingerprint);
    let native = "1".repeat(32);
    let owned = Ledger {
        workers: vec![
            ("willow".into(), "site-digest".into()),
            ("willow-data".into(), "data-digest".into()),
        ],
        buckets: vec!["willow-site".into(), "willow-data".into()],
        databases: vec!["willow-data".into()],
        domains: vec!["willow.shared.example".into()],
        multipart: Some(pigeon_capabilities::instances::data_mint::Minted {
            token: native.clone(),
            name: "existing-token".into(),
            bucket: "willow-data".into(),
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
        id: "willow-private-audit".into(),
    };
    assert_eq!(group.owner(&audit).unwrap().owner, "willow");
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
                "willow",
                "source",
                &[incoming[0].clone(), audit],
                0,
                "claim"
            )
            .is_err()
    );
    group
        .reserve_stage("willow", "source", &incoming, 0, "claim")
        .unwrap();
    assert!(!group.members.contains("source"));
    assert!(group.prepare(&incumbent, &[]).is_err());
    assert!(group.finish("claim"));
    let maintenance = Step::Migrate {
        database: "willow-data".into(),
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
                    name: "willow-new".into(),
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
                    bucket: "willow-private-audit".into()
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
                    bucket: "willow-data".into(),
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
        "willow",
        &account,
        "willow",
        "willow-site",
        "willow.shared.example",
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
            ("willow".into(), "site".into()),
            ("willow-data".into(), "data".into()),
        ],
        buckets: vec!["willow-site".into(), "willow-data".into()],
        databases: vec!["willow-data".into()],
        domains: vec!["willow.shared.example".into()],
        ..Ledger::default()
    };
    let owner = Ownership {
        worker: "willow-data".into(),
        namespace: "4".repeat(32),
        application: "willow-data-ingest".into(),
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
                    database: "willow-data".into(),
                    migrations: vec!["maintenance".into()]
                }]
            )
            .is_ok()
    );
    let upload = |runtime| {
        serde_json::from_value(json!({
            "step":"upload_data_worker", "name":"willow-data", "artifact":"a",
            "bucket":"willow-data", "database":"willow-data", "module":"b",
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

fn data_tenant(account: &str, data: serde_json::Value) -> Instance {
    let mut value = json!({
        "id": "dawn",
        "title": "dawn",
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
/// stores, email, backups and other capabilities stay outside a tenant's footprint.
#[test]
fn shared_account_admits_a_data_only_tenant_with_exact_claims() {
    use pigeon_capabilities::instances::tenancy::{Group, Kind, profile_problem, resources};

    let account = "a".repeat(32);
    let dawn = data_tenant(&account, json!({"placement": "own_worker"}));
    assert_eq!(profile_problem(&dawn), None);
    let reserved = resources(&dawn);
    let claimed: Vec<(Kind, &str)> = reserved.iter().map(|r| (r.kind, r.id.as_str())).collect();
    assert_eq!(
        claimed,
        vec![
            (Kind::Worker, "dawn-data"),
            (Kind::Bucket, "dawn-data"),
            (Kind::Database, "dawn-data"),
        ]
    );

    // A bare tenant, with nothing yet, is admissible too.
    let bare = data_tenant(&account, json!(null));
    assert_eq!(profile_problem(&bare), None);
    assert!(resources(&bare).is_empty());

    for (data, why) in [
        (json!({"placement": "inline"}), "own Worker"),
        (
            json!({"placement": "own_worker", "multipart_mint": true}),
            "no backup",
        ),
        (
            json!({"placement": "own_worker", "addresses": [{"local": "x"}]}),
            "no backup",
        ),
    ] {
        let refused = profile_problem(&data_tenant(&account, data)).unwrap();
        assert!(refused.contains(why), "{refused}");
    }
    let mut named = dawn.clone();
    named.worker = Some("dawn".into());
    assert!(
        profile_problem(&named)
            .unwrap()
            .contains("Worker and sites")
    );

    let mut inventory = Group::new(account.clone());
    inventory.admit("dawn", inventory.revision).unwrap();
    let upload = json!({"step": "upload_data_worker", "name": "dawn-data",
        "artifact": "a", "bucket": "dawn-data", "database": "dawn-data",
        "module": "m", "replaces": false});
    let steps = vec![
        data_step(json!({"step": "create_bucket", "name": "dawn-data", "jurisdiction": null})),
        data_step(json!({"step": "create_database", "name": "dawn-data"})),
        data_step(json!({"step": "migrate", "database": "dawn-data", "migrations": ["0001"]})),
        data_step(upload.clone()),
        data_step(json!({"step": "enable_workers_dev", "name": "dawn-data"})),
    ];
    let proof = inventory.prepare(&dawn, &steps).unwrap();
    assert_eq!(proof.resources.len(), 3);

    // Writes outside the claims, or binding anything account-wide, are refused.
    for step in [
        json!({"step": "create_database", "name": "noisy-data"}),
        json!({"step": "upload_data_worker", "name": "dawn-data", "artifact": "a",
               "bucket": "noisy-data", "database": "dawn-data", "module": "m", "replaces": false}),
        {
            let mut u = upload.clone();
            u["backup"] = json!("dawn-backup");
            u
        },
        {
            let mut u = upload.clone();
            u["mail_import"] = json!(true);
            u
        },
        json!({"step": "create_queue", "name": "dawn-data-backup"}),
        json!({"step": "create_secrets_store", "name": "default_secrets_store"}),
    ] {
        assert!(
            inventory
                .prepare(&dawn, &[data_step(step.clone())])
                .is_err(),
            "{step}"
        );
    }

    // A sibling already holding a name keeps it.
    let mut taken = Group::new(account.clone());
    taken.admit("dawn", taken.revision).unwrap();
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
            .all(|r| !resources(&dawn).contains(r))
    );
}
