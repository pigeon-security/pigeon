use pigeon_capabilities::instances::tenancy::evidence::{
    exact_domain, exact_zone, expected_binding, mail_evidence,
};
use serde_json::json;

#[test]
fn conversion_evidence_requires_exact_active_zone_and_domain_ownership() {
    let account = "a".repeat(32);
    let zone = "e".repeat(32);
    let dns = json!([{"name":"example.test","status":"active","id":zone,"account":{"id":account}}]);
    assert_eq!(exact_zone(&account, "example.test", &dns).unwrap(), zone);
    assert!(exact_zone(&"b".repeat(32), "example.test", &dns).is_err());
    assert!(exact_zone(&account, "another.test", &dns).is_err());
    let hosted = json!({"id":"original-id","hostname":"www.example.test","zone_id":zone,"service":"incumbent","environment":"production"});
    assert_eq!(
        exact_domain(
            "www.example.test",
            "incumbent",
            &zone,
            std::slice::from_ref(&hosted)
        )
        .unwrap()
        .provider_id,
        "original-id"
    );
    assert!(
        exact_domain(
            "www.example.test",
            "sibling",
            &zone,
            std::slice::from_ref(&hosted)
        )
        .is_err()
    );
    assert!(
        exact_domain(
            "www.example.test",
            "incumbent",
            &"f".repeat(32),
            std::slice::from_ref(&hosted)
        )
        .is_err()
    );
    assert!(
        exact_domain(
            "www.example.test",
            "incumbent",
            &zone,
            &[hosted.clone(), hosted.clone()]
        )
        .is_err()
    );
    let mut drifted = hosted;
    drifted["environment"] = json!("staging");
    assert!(exact_domain("www.example.test", "incumbent", &zone, &[drifted]).is_err());
}

#[test]
fn conversion_evidence_pins_site_and_inline_data_bindings() {
    let settings = json!({"bindings":[
        {"type":"r2_bucket","name":"SITE","bucket_name":"site"},
        {"type":"r2_bucket","name":"DATA","bucket_name":"data"},
        {"type":"d1","name":"DB","id":"db-live","database_id":"db-live"}
    ]});
    assert!(expected_binding(&settings, "SITE", "r2_bucket", "site"));
    assert!(expected_binding(&settings, "DATA", "r2_bucket", "data"));
    assert!(expected_binding(&settings, "DB", "d1", "db-live"));
    assert!(!expected_binding(&settings, "SITE", "r2_bucket", "sibling"));
    let mut ambiguous = settings;
    ambiguous["bindings"][2]["database_id"] = json!("db-sibling");
    assert!(!expected_binding(&ambiguous, "DB", "d1", "db-live"));
    ambiguous["bindings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"r2_bucket","name":"SITE","bucket_name":"another"}));
    assert!(!expected_binding(&ambiguous, "SITE", "r2_bucket", "site"));
}

#[test]
fn conversion_evidence_preserves_owned_mail_catchall_without_exposing_recipients() {
    let routing = json!({"enabled":true,"name":"example.test"});
    let catchall = json!({"enabled":true,"matchers":[{"type":"all", "value":null}],"actions":[{"type":"worker","value":["incumbent"]}]});
    let first =
        json!({"id":"first","actions":[{"type":"forward","value":["person@example.test"]}]});
    let second = json!({"id":"second","enabled":false});
    let baseline = mail_evidence(
        Some(&routing),
        Some(&catchall),
        &[first.clone(), second.clone()],
        Some("incumbent"),
    )
    .unwrap();
    assert!(baseline.0);
    assert!(!baseline.1.contains("person@example.test"));
    let reordered = mail_evidence(
        Some(&routing),
        Some(&catchall),
        &[second.clone(), first],
        Some("incumbent"),
    )
    .unwrap();
    assert_eq!(reordered, baseline);
    assert_ne!(
        mail_evidence(
            Some(&routing),
            Some(&catchall),
            &[second],
            Some("incumbent")
        )
        .unwrap(),
        baseline
    );
    assert!(mail_evidence(Some(&routing), Some(&catchall), &[], Some("sibling")).is_err());
    assert!(mail_evidence(Some(&routing), None, &[], Some("incumbent")).is_err());
    assert!(mail_evidence(None, Some(&catchall), &[], Some("incumbent")).is_err());
}

#[test]
fn conversion_evidence_pins_only_exact_zone_mx_and_detects_priority_drift() {
    use pigeon_capabilities::instances::tenancy::evidence::mail_mx_digest;
    let mx = json!({"type":"MX","name":"example.test","content":"route1.mx.cloudflare.net.","priority":6});
    let initial = mail_mx_digest("example.test", std::slice::from_ref(&mx)).unwrap();
    assert!(mail_mx_digest("sibling.test", std::slice::from_ref(&mx)).is_err());
    let mut changed = mx;
    changed["priority"] = json!(40);
    assert_ne!(
        mail_mx_digest("example.test", std::slice::from_ref(&changed)).unwrap(),
        initial
    );
    changed["content"] = json!("other.example.test");
    assert!(mail_mx_digest("example.test", &[changed]).is_err());
}
