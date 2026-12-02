//! The console, mail, changelog and architecture views of the core Worker.

use super::*;

fn console_sign_in_and_a_write_assertion(
    key: &p256::ecdsa::SigningKey,
    challenge: &str,
    origin: &str,
    tamper: bool,
) -> pigeon_core::webauthn::Assertion {
    use p256::ecdsa::{Signature, signature::Signer};
    use pigeon_core::webauthn::{Assertion, b64url};
    use sha2::{Digest, Sha256};
    let client =
        format!(r#"{{"type":"webauthn.get","challenge":"{challenge}","origin":"{origin}"}}"#);
    let mut auth = Sha256::digest(b"platform.pigeon.dev").to_vec();
    auth.extend_from_slice(&[0x05, 0, 0, 0, 1]);
    let mut msg = auth.clone();
    msg.extend_from_slice(&Sha256::digest(client.as_bytes()));
    let sig: Signature = key.sign(&msg);
    if tamper {
        auth[36] ^= 0xff;
    }
    Assertion {
        id: b64url(b"cred-1"),
        client_data: b64url(client.as_bytes()),
        authenticator_data: b64url(&auth),
        signature: b64url(sig.to_der().as_bytes()),
    }
}

#[test]
fn console_sign_in_and_a_write() {
    use p256::ecdsa::SigningKey;
    use pigeon_capabilities::console::session::*;
    use pigeon_core::webauthn::{Credential, RelyingParty, assert as verify, b64url};

    // Sign-in: the passkey's assertion verifies; a forged one does not.
    let key = SigningKey::random(&mut rand::rngs::OsRng);
    let other = SigningKey::random(&mut rand::rngs::OsRng);
    let cred = Credential {
        id: b64url(b"cred-1"),
        point: key
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec(),
        sign_count: 0,
    };
    let rp = RelyingParty {
        id: "platform.pigeon.dev",
        origin: "https://platform.pigeon.dev",
    };
    let good = "https://platform.pigeon.dev";
    let attempt = |k: &SigningKey, signed: &str, origin: &str, tamper: bool, expect: &str| {
        let a = console_sign_in_and_a_write_assertion(k, signed, origin, tamper);
        verify(&a, &cred, expect, &rp).ok()
    };
    let ch = "Y2hhbGxlbmdl";
    assert_eq!(attempt(&key, ch, good, false, ch), Some(1));
    assert_eq!(attempt(&other, ch, good, false, ch), None);
    assert_eq!(attempt(&key, "b3RoZXI", good, false, ch), None);
    assert_eq!(attempt(&key, ch, "https://evil.example", false, ch), None);
    assert_eq!(attempt(&key, ch, good, true, ch), None);

    // The session cookie, and the ones ignored.
    let c = cookie("pgn_ss_AbC-12_xyz");
    assert!(c.starts_with("__Host-pigeon_session=pgn_ss_AbC-12_xyz; "));
    for attr in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Strict",
        "Max-Age=28800",
    ] {
        assert!(c.split("; ").any(|part| part == attr), "{attr}");
    }
    assert!(!c.contains("Domain"));
    assert!(clear().starts_with("__Host-pigeon_session=; ") && clear().ends_with("; Max-Age=0"));
    // Sign-out needs the session: a live one is ended, an expired one only has its cookie
    // cleared (so signing out after expiry still works), and none at all is refused, even from
    // this site's own page.
    assert_eq!(sign_out(Some("pgn_ss_live"), true), SignOut::End);
    assert_eq!(sign_out(Some("pgn_ss_gone"), false), SignOut::Clear);
    assert_eq!(sign_out(None, false), SignOut::Refuse);
    assert_eq!(sign_out(None, true), SignOut::Refuse);
    assert_eq!(
        sign_out(token_from(&format!("{COOKIE}=not-a-session")), false),
        SignOut::Refuse
    );
    let t = "pgn_ss_AbC-12_xyz";
    assert_eq!(
        token_from(&format!("theme=dark;  {COOKIE}={t};lang=en")),
        Some(t)
    );
    let long = format!("{PREFIX}{}", "a".repeat(100 - PREFIX.len()));
    assert_eq!(token_from(&format!("{COOKIE}={long}")), Some(long.as_str()));
    assert_eq!(token_from(&format!("{COOKIE}={long}a")), None);
    for bad in [
        "pigeon_session=pgn_ss_AbC123".to_string(),
        format!("{COOKIE}=pgn_xx_AbC123"),
        format!("{COOKIE}=pgn_ss_AbC+123"),
        format!("{COOKIE}={PREFIX}"),
    ] {
        assert_eq!(token_from(&bad), None, "{bad}");
    }

    // Idle, too old, or from the future: not fresh.
    let now = 10 * MAX_MS;
    assert!(fresh(now - 1000, now - IDLE_MS + 1, now));
    assert!(!fresh(now - IDLE_MS, now - IDLE_MS, now));
    assert!(fresh(now - MAX_MS + 1, now, now));
    assert!(!fresh(now - MAX_MS, now, now));
    assert!(fresh(now + 60_000, now + 60_000, now));
    assert!(!fresh(now, now + 60_001, now));

    // A write comes from this origin, as JSON.
    let host = "platform.pigeon.dev";
    assert!(same_origin(Some(good), host));
    assert!(same_origin(Some("https://PLATFORM.pigeon.dev"), host));
    for bad in [
        "null",
        "http://platform.pigeon.dev",
        "https://platform.pigeon.dev:8443",
        "https://platform.pigeon.dev/",
        "https://evilplatform.pigeon.dev",
        "https://platform.pigeon.dev.evil.example",
    ] {
        assert!(!same_origin(Some(bad), host), "{bad}");
    }
    assert!(!same_origin(None, host));
    assert!(json_content(Some("Application/JSON; charset=utf-8")));
    assert!(!json_content(Some("application/jsonp")) && !json_content(None));

    // A write's passkey signs the challenge kept for its own purpose; another one's fails.
    use pigeon_capabilities::console::write::{action, digest, purpose};
    let a = action("land-approve").unwrap();
    let (p1, p2) = (
        purpose(a, &digest(a, "u1", &json!("L1"), &json!({}), None)),
        purpose(a, &digest(a, "u1", &json!("L2"), &json!({}), None)),
    );
    assert_ne!(p1, p2);
    let signed = b64url(p1.as_bytes());
    assert_eq!(attempt(&key, &signed, good, false, &signed), Some(1));
    assert_eq!(
        attempt(&key, &signed, good, false, &b64url(p2.as_bytes())),
        None
    );
}

/// A bearer names the card approver but cannot answer their passkey challenge.
#[test]
fn core_card_approve_finish_requires_the_persons_passkey() {
    use p256::ecdsa::SigningKey;
    use pigeon_capabilities::console::write::{Step, digest, purpose, route};
    use pigeon_capabilities::passkeys::Passkeys;
    use pigeon_core::{approval, oauth::hash, webauthn::b64url};
    use std::cell::Cell;

    let passkeys = Passkeys {
        host: "platform.pigeon.dev".into(),
        site_name: "Pigeon".into(),
    };
    let (action, step) = route("/console/write/card-approve/finish").unwrap();
    assert!(action.by_bearer);
    assert_eq!(step, Step::Finish);
    let mut body = json!({ "target": "c1", "change": {}, "challenge_id": "ch1" });
    let target = action.target(&body["target"]).unwrap();
    let change = action.change(&body["change"], step).unwrap();
    let anchor = approval::purpose("c1", &hash("card contents"));
    let purpose = purpose(
        action,
        &digest(
            action,
            "person-a",
            &target,
            &action.bound(&change),
            Some(&anchor),
        ),
    );

    let key = SigningKey::random(&mut rand::rngs::OsRng);
    let point = b64url(key.verifying_key().to_encoded_point(false).as_bytes());
    let id = b64url(b"cred-1");
    let challenge = b64url(b"card approval challenge");
    let takes = Cell::new(0);
    let touches = Cell::new(0);
    let finish = |body: &Value| {
        // The production verifier does everything except talk to the real Directory.
        token_block_on(passkeys.sign_in_finish_with_directory(
            &purpose,
            body,
            Some("person-a"),
            async |op, args| match op {
                "challenge.take" => {
                    assert_eq!(args, json!({ "id": "ch1", "purpose": purpose }));
                    takes.set(takes.get() + 1);
                    Ok(json!(challenge))
                }
                "passkey.get" => {
                    assert_eq!(args, json!({ "id": id }));
                    Ok(json!({
                        "id": id, "user_id": "person-a", "point": point, "sign_count": 0,
                        "name": "Test passkey", "created_at": 0,
                    }))
                }
                "passkey.touch" => {
                    assert_eq!(args, json!({ "id": id, "sign_count": 1 }));
                    touches.set(touches.get() + 1);
                    Ok(Value::Null)
                }
                _ => panic!("unexpected Directory operation: {op}"),
            },
        ))
    };

    assert!(
        finish(&body)
            .unwrap_err()
            .to_string()
            .contains("`assertion` is required")
    );
    assert_eq!(
        takes.get(),
        0,
        "unsigned finish leaves the challenge unused"
    );
    assert_eq!(touches.get(), 0);

    let assertion = |signer: &SigningKey| {
        let a = console_sign_in_and_a_write_assertion(
            signer,
            &challenge,
            "https://platform.pigeon.dev",
            false,
        );
        json!({
            "id": a.id, "clientDataJSON": a.client_data,
            "authenticatorData": a.authenticator_data, "signature": a.signature,
        })
    };
    body["assertion"] = assertion(&SigningKey::random(&mut rand::rngs::OsRng));
    assert!(
        finish(&body)
            .unwrap_err()
            .to_string()
            .contains("the signature does not verify")
    );
    assert_eq!(takes.get(), 1);
    assert_eq!(
        touches.get(),
        0,
        "the wrong signature does not advance the counter"
    );

    // The stub supplies a fresh challenge with the same contents for this independent attempt.
    body["assertion"] = assertion(&key);
    assert_eq!(finish(&body).unwrap().user_id, "person-a");
    assert_eq!(touches.get(), 1);
}

/// The email parser (`pigeon_email`): raw MIME in, a typed message and its blobs out. It covers
/// headers kept in order, decoded subject and names, addresses with groups flattened, the
/// bodies, attachments stored once by content, signals, a JSON round trip, and bad input
/// returned as an error.
#[test]
fn email_parses_a_multipart_message() {
    use pigeon_email::{ContentRef, Error, Message, Role, Source, parse};

    let pdf = b"%PDF-1.4 test";
    let names = [
        "Received",
        "Received",
        "Authentication-Results",
        "Message-ID",
        "In-Reply-To",
        "References",
        "List-Id",
        "List-Unsubscribe",
        "Date",
        "Subject",
        "From",
        "To",
        "Cc",
        "MIME-Version",
        "Content-Type",
    ];
    let sample = [
        "Received: from mx.example.net (mx.example.net [192.0.2.1])",
        "\tby mail.example.org with ESMTPS; Mon, 23 Nov 2026 10:15:05 +0100",
        "Received: from client.example.net by mx.example.net; Mon, 23 Nov 2026 10:15:02 +0100",
        "Authentication-Results: mail.example.org; spf=pass smtp.mailfrom=example.com;",
        " dkim=pass header.d=example.com; dmarc=pass header.from=example.com",
        "Message-ID: <msg-1@example.com>",
        "In-Reply-To: <prev-1@example.com>",
        "References: <root-1@example.com> <prev-1@example.com>",
        "List-Id: Billing news <news.example.com>",
        "List-Unsubscribe: <mailto:unsub@example.com>",
        "Date: Mon, 23 Nov 2026 10:15:00 +0100",
        "Subject: =?UTF-8?B?UmVjaG51bmcgZsO8ciBOb3ZlbWJlcg==?=",
        "From: =?UTF-8?B?QsO8cm8gQmlsbGluZw==?= <Billing@Example.COM>",
        "To: Ann <ann@example.org>, bob@example.org",
        "Cc: team: cy@example.org, Di <di@example.net>;",
        "MIME-Version: 1.0",
        "Content-Type: multipart/mixed; boundary=\"outer\"",
        "",
        "--outer",
        "Content-Type: multipart/alternative; boundary=\"alt\"",
        "",
        "--alt",
        "Content-Type: text/plain; charset=utf-8",
        "",
        "Your invoice is attached.",
        "--alt",
        "Content-Type: text/html; charset=utf-8",
        "",
        "<p>Your invoice is attached.</p>",
        "--alt--",
        "--outer",
        "Content-Type: application/pdf; name=\"invoice.pdf\"",
        "Content-Disposition: attachment; filename=\"invoice.pdf\"",
        "Content-Transfer-Encoding: base64",
        "",
        "JVBERi0xLjQgdGVzdA==",
        "--outer",
        "Content-Type: image/png; name=\"logo.png\"",
        "Content-Disposition: inline; filename=\"logo.png\"",
        "Content-ID: <logo@x>",
        "Content-Transfer-Encoding: base64",
        "",
        "iVBORw0KGgo=",
        "--outer",
        "Content-Type: application/pdf; name=\"copy.pdf\"",
        "Content-Disposition: attachment; filename=\"copy.pdf\"",
        "Content-Transfer-Encoding: base64",
        "",
        "JVBERi0xLjQgdGVzdA==",
        "--outer--",
        "",
    ]
    .join("\r\n");
    let source = Source::EmailRouting {
        envelope_from: "bounce@example.com".into(),
        envelope_to: "Me@Example.ORG".into(),
    };
    let parsed = parse(sample.as_bytes(), source.clone()).unwrap();
    let m = &parsed.message;

    assert_eq!(m.schema, 1);
    assert_eq!(m.raw, ContentRef::of(sample.as_bytes()));
    let key = m.raw.key();
    assert_eq!(
        key,
        format!(
            "blobs/sha256/{}/{}/{}",
            &m.raw.sha256[0..2],
            &m.raw.sha256[2..4],
            m.raw.sha256
        )
    );
    assert_eq!(m.raw.sha256.len(), 64);

    // Every header is kept, in order; the folded Received is unfolded in `decoded`.
    let got: Vec<&str> = m.headers.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(got, names);
    assert!(m.headers[0].value.contains("\r\n\tby mail.example.org"));
    assert_eq!(
        m.headers[0].decoded.as_deref(),
        Some(
            "from mx.example.net (mx.example.net [192.0.2.1]) \
             by mail.example.org with ESMTPS; Mon, 23 Nov 2026 10:15:05 +0100"
        )
    );
    assert_eq!(m.headers[3].decoded, None);

    assert_eq!(m.subject.as_deref(), Some("Rechnung für November"));
    assert_eq!(m.date.as_deref(), Some("2026-11-23T09:15:00Z"));
    assert_eq!(m.message_id.as_deref(), Some("msg-1@example.com"));
    assert_eq!(m.in_reply_to, ["prev-1@example.com"]);
    assert_eq!(m.references, ["root-1@example.com", "prev-1@example.com"]);

    assert_eq!(m.from.len(), 1);
    assert_eq!(m.from[0].name.as_deref(), Some("Büro Billing"));
    assert_eq!(m.from[0].address, "Billing@Example.COM");
    assert_eq!(m.from[0].normalized, "billing@example.com");
    assert_eq!(m.from[0].domain, "example.com");
    assert_eq!(m.to.len(), 2);
    let cc: Vec<&str> = m.cc.iter().map(|a| a.normalized.as_str()).collect();
    assert_eq!(cc, ["cy@example.org", "di@example.net"]);
    let people = m.participants();
    for role in [Role::From, Role::To, Role::Cc] {
        assert!(people.iter().any(|(r, _)| *r == role));
    }
    assert!(
        people
            .iter()
            .any(|(r, a)| *r == Role::DeliveredTo && a.normalized == "me@example.org")
    );
    assert!(m.delivered_to.iter().any(|a| a.address == "Me@Example.ORG"));

    assert!(
        m.text
            .as_deref()
            .unwrap_or_default()
            .contains("Your invoice is attached.")
    );
    let html = m.html.as_ref().unwrap();
    let html_bytes = b"<p>Your invoice is attached.</p>";
    assert_eq!(html, &ContentRef::of(html_bytes));
    assert!(
        parsed
            .blobs
            .iter()
            .any(|(c, b)| c == html && b == html_bytes)
    );

    assert_eq!(m.attachments.len(), 3);
    let pdf_ref = ContentRef::of(pdf);
    let pdfs: Vec<_> = m
        .attachments
        .iter()
        .filter(|a| a.content_type == "application/pdf")
        .collect();
    assert_eq!(pdfs.len(), 2);
    assert!(pdfs.iter().all(|a| a.content == pdf_ref));
    assert_eq!(pdfs[0].filename.as_deref(), Some("invoice.pdf"));
    assert_eq!(pdfs[1].filename.as_deref(), Some("copy.pdf"));
    assert_eq!(
        parsed.blobs.iter().filter(|(c, _)| *c == pdf_ref).count(),
        1
    );
    // The HTML body, the PDF and the PNG: three distinct blobs.
    assert_eq!(parsed.blobs.len(), 3);
    let logo = m
        .attachments
        .iter()
        .find(|a| a.content_type == "image/png")
        .unwrap();
    assert_eq!(logo.content_id.as_deref(), Some("logo@x"));
    assert_eq!(logo.disposition.as_deref(), Some("inline"));

    let s = &m.taxonomy.signals;
    assert!(s.is_reply);
    assert!(!s.is_forward);
    assert!(s.has_attachments);
    assert_eq!(
        s.list_id.as_deref(),
        Some("Billing news <news.example.com>")
    );
    assert!(s.list_unsubscribe);
    for method in ["spf", "dkim", "dmarc"] {
        assert!(
            s.auth
                .iter()
                .any(|a| a.method == method && a.result == "pass")
        );
    }
    assert_eq!(m.taxonomy.doc_type, None);
    assert!(m.taxonomy.labels.is_empty());

    // The JSON round trip keeps the message, and parsing twice gives the same result.
    let json = serde_json::to_string(m).unwrap();
    let back: Message = serde_json::from_str(&json).unwrap();
    assert_eq!(&back, m);
    assert_eq!(parse(sample.as_bytes(), source).unwrap(), parsed);

    // Bad input is returned as an error, never a panic.
    assert_eq!(
        parse(b"", Source::Upload { name: None }).unwrap_err(),
        Error::Empty
    );
    // mail-parser finds no header section in binary junk, so parse returns NotMime.
    let junk = parse(b"\x00\x01 not mail", Source::Upload { name: None });
    assert!(matches!(junk, Err(Error::NotMime(_))));
}

#[test]
fn core_changelog_from_history() {
    use pigeon_capabilities::changelog::wants_event;
    use pigeon_core::changelog::{
        Entry, State, date_utc, landing_of, newest_days, render, subject, walk,
    };
    use pigeon_core::pack;
    use std::collections::BTreeMap;

    let dir = repo("changelog");
    // Commits at fixed times: two on 2026-11-21 UTC (the second at 00:30 +02:00 on the 22nd,
    // still the 21st in UTC), then two on 2026-11-22 UTC.
    let at = |message: &str, date: &str| -> String {
        std::fs::write(dir.join("f"), message).unwrap();
        git(&dir, &["add", "f"], None);
        let ok = Command::new("git")
            .args(["commit", "-q", "-m", message])
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(ok.success());
        String::from_utf8(git(&dir, &["rev-parse", "HEAD"], None))
            .unwrap()
            .trim()
            .to_string()
    };
    let a = at("first\n\nbody", "2026-11-21T09:00:00+00:00");
    let b = at("second", "2026-11-22T00:30:00+02:00");
    let c = at("third", "2026-11-22T08:00:00+00:00");
    let d = at("fourth", "2026-11-22T20:00:00+00:00");
    let all = |tip: &str| {
        pack::objects(&git(
            &dir,
            &["pack-objects", "--stdout", "--revs", "-q"],
            Some(&format!("{tip}\n")),
        ))
        .unwrap()
    };

    // Backfill: every commit, newest first, with its subject and committer time.
    let full = walk(&all(&d), &d, None).unwrap();
    let shas: Vec<&str> = full.iter().map(|e| e.sha.as_str()).collect();
    assert_eq!(shas, [d.as_str(), c.as_str(), b.as_str(), a.as_str()]);
    assert_eq!(full[3].subject, "first");
    assert_eq!(date_utc(full[2].unix), "2026-11-21");
    // Incremental: only what is new since the last processed commit, which joins the old
    // entries into the full list; a stop not on the history is an error.
    let old = walk(&all(&b), &b, None).unwrap();
    let since = pack::objects(&pack(&dir, &d, &b)).unwrap();
    let mut new = walk(&since, &d, Some(&b)).unwrap();
    assert_eq!(new.len(), 2);
    new.extend(old);
    assert_eq!(new, full);
    assert!(walk(&all(&d), &d, Some(&"0".repeat(40))).is_err());
    assert!(
        walk(&since, &d, None).is_err(),
        "a missing commit is an error"
    );

    // The render: dates newest first, short ids, a landing id only where a note names it.
    let mut landings = BTreeMap::new();
    landings.insert(d.clone(), "L1".to_string());
    let md = render(&full, &landings, None);
    let day22 = md.find("## 2026-11-22").unwrap();
    let day21 = md.find("## 2026-11-21").unwrap();
    assert!(md.starts_with("# Changelog of main\n") && day22 < day21);
    assert!(md.contains(&format!("- fourth (`{}`, landing `L1`)\n", &d[..7])));
    assert!(md.contains(&format!("- third (`{}`)\n", &c[..7])));
    assert!(md.find("- fourth").unwrap() < md.find("- third").unwrap());
    assert!(md[day21..].contains("- second") && md[day21..].contains("- first"));
    let one = render(&full, &landings, Some(1));
    assert!(one.contains("## 2026-11-22") && !one.contains("## 2026-11-21"));
    assert_eq!(newest_days(&md, 1).trim_end(), one.trim_end());
    assert_eq!(newest_days(&md, 5), md);

    // Notes, dates and subjects.
    assert_eq!(
        landing_of("landing L1 state=landed by=x test=- deploy=- approved_by=- at=t\n"),
        Some("L1".to_string())
    );
    assert_eq!(landing_of("junk"), None);
    assert_eq!(landing_of("landing state=x"), None);
    assert_eq!(date_utc(0), "1970-01-01");
    assert_eq!(date_utc(1_709_164_800), "2024-02-29");
    assert_eq!(date_utc(-1), "1969-12-31");
    let _ = date_utc(i64::MIN);
    assert_eq!(subject("  \n"), "(no subject)");
    assert_eq!(subject(&"x".repeat(150)).chars().count(), 101);
    let state = State {
        version: 1,
        main: d.clone(),
        entries: vec![Entry {
            sha: d.clone(),
            unix: 1,
            subject: "s".into(),
        }],
    };
    let back: State = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    assert_eq!(back, state);

    // It follows pushes to main and the landing notes of its repository, nothing else.
    let push = |r: &str| json!({ "payload": { "ref": r, "repo": "pigeon" } });
    assert!(wants_event("pigeon", "main", &push("refs/heads/main")));
    assert!(wants_event("pigeon", "main", &push("refs/notes/land")));
    assert!(!wants_event("pigeon", "main", &push("refs/heads/claude/x")));
    assert!(!wants_event(
        "pigeon",
        "main",
        &push("refs/notes/changelog")
    ));
    assert!(!wants_event(
        "pigeon",
        "main",
        &json!({ "payload": { "ref": "refs/heads/main", "repo": "other" } })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The architecture model draws one Worker for each entry of ci/workers.toml, each from its own
/// wrangler.toml, with its tools, Durable Object ownership, bindings and externals, and nothing
/// secret. Every Worker of the map is in the model and in the drawing.
#[test]
fn core_architecture_draws_every_worker_in_the_map() {
    use pigeon_capabilities::architecture::{
        Architecture, Source, Wrangler, built, describe, public,
    };
    use pigeon_capabilities::public_host::PublicHost;
    use pigeon_capabilities::remote::{Binding, Remote};
    use pigeon_capabilities::{Capability, Hosted};
    use pigeon_contract::CapabilityManifest;

    // The repository's files, as core embeds them: the map, each Worker's wrangler.toml and Rust.
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while !root.join("ci/workers.toml").exists() {
        assert!(root.pop(), "ci/workers.toml is above the checkout");
    }
    fn rust(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if p.is_dir() {
                rust(&p, root, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    let map_text = std::fs::read_to_string(root.join("ci/workers.toml")).unwrap();
    let map = pigeon_core::lanes::parse(&map_text).expect("the map parses");
    let mut files: Vec<(String, String)> = vec![("ci/workers.toml".into(), map_text.clone())];
    for w in map.platform_workers() {
        let toml = std::fs::read_to_string(root.join(&w.dir).join("wrangler.toml"))
            .unwrap_or_else(|_| panic!("{} has a wrangler.toml", w.dir));
        files.push((format!("{}/wrangler.toml", w.dir), toml));
    }
    // Every crate's Rust, as core's build.rs embeds it: a Worker is built from the libraries it
    // links too.
    let mut crates: Vec<PathBuf> = std::fs::read_dir(root.join("src"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    crates.sort();
    for krate in crates {
        rust(&krate.join("src"), &root, &mut files);
    }
    let sources: Vec<Source> = files
        .iter()
        .map(|(path, text)| Source { path, text })
        .collect();
    let paths: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();

    // The capabilities core hosts: its own, and the capability Workers' from their manifests.
    let remote =
        |binding: &'static str, worker: &'static str, manifest: Value| -> Box<dyn Capability> {
            let spec: CapabilityManifest = serde_json::from_value(manifest).unwrap();
            Box::new(Remote::new(&Binding { binding, worker }, spec))
        };
    let tool = |name: &str| json!({ "name": name, "description": "A tool.", "inputSchema": { "type": "object" } });
    let proxy_host = PublicHost {
        zone: "pigeon.dev".into(),
        host: "proxy.pigeon.dev".into(),
        worker: "pigeon-proxy".into(),
        also: vec!["pigeon-platform".into()],
        tool: "setup_proxy_host",
    };
    let capabilities: Vec<Box<dyn Capability>> = vec![
        Box::new(Architecture),
        Box::new(proxy_host),
        remote(
            "MODELS",
            "pigeon-model-gateway",
            json!({
                "name": "models",
                "tools": [tool("models_submit")],
                "footprint": { "gateways": ["pigeon"], "externals": [
                    { "name": "AI Gateway", "kind": "model gateway", "detail": "gateway pigeon" }
                ] }
            }),
        ),
        remote(
            "CI",
            "pigeon-ci-gateway",
            json!({
                "name": "ci",
                "tools": [tool("ci_status")],
                "footprint": { "queues": ["pigeon-ci-events"], "externals": [
                    { "name": "Buildkite", "kind": "CI connector", "detail": "secret-detail" }
                ], "hostnames": [
                    { "host": "fake.pigeon.dev", "worker": "pigeon-ci-gateway", "by": "ci",
                      "access": ["fake-token"] },
                    { "host": "elsewhere.example.net", "worker": "pigeon-ci-gateway", "by": "ci" }
                ] }
            }),
        ),
        remote(
            "SITES",
            "pigeon-sites",
            json!({ "name": "sites", "tools": [tool("site_render")] }),
        ),
        remote(
            "AI_AGENTS",
            "pigeon-ai-agents",
            json!({ "name": "ai_agents", "tools": [tool("ai_agents_start")], "footprint": null }),
        ),
        Box::new(pigeon_capabilities::cloud_scope::Inline),
    ];
    let hosted = Hosted {
        worker: "pigeon-platform",
        capabilities: &capabilities,
        sources: &paths,
    };
    let described = describe(&sources, &hosted);
    let drawing = &built(&hosted).page;
    let model = serde_json::to_value(&described).unwrap();

    // One Worker per entry of the map, in its order, each in the drawing; an artifact lane (the
    // data Worker's build) is no Worker and is not drawn.
    let all = model["workers"].as_array().unwrap();
    let drawn: Vec<&str> = all.iter().map(|w| w["name"].as_str().unwrap()).collect();
    let scripts = map.scripts();
    assert_eq!(drawn, scripts, "every Worker in ci/workers.toml, once");
    assert!(!drawn.contains(&"pigeon-data-artifacts"));
    assert!(
        drawn.contains(&"pigeon-proxy"),
        "the proxy Worker has no binding from core"
    );
    for script in &scripts {
        assert!(drawing.contains(script), "{script} is in the drawing");
    }
    let worker = |name: &str| -> Value {
        all.iter()
            .find(|w| w["name"] == name)
            .unwrap_or_else(|| panic!("{name} is drawn"))
            .clone()
    };
    let strs = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    };

    // Tools are the owning Worker's; core merges them into /mcp.
    assert_eq!(
        strs(&worker("pigeon-model-gateway")["tools"]),
        ["models_submit"]
    );
    assert_eq!(strs(&worker("pigeon-ci-gateway")["tools"]), ["ci_status"]);
    assert_eq!(strs(&worker("pigeon-sites")["tools"]), ["site_render"]);
    assert_eq!(
        worker("pigeon-model-gateway")["merged_into"],
        "pigeon-platform"
    );
    let core_tools = strs(&worker("pigeon-platform")["tools"]);
    assert!(core_tools.contains(&"architecture_describe".into()));
    assert!(!core_tools.contains(&"models_submit".into()));
    assert_eq!(worker("pigeon-ci-gateway")["lane"], "ci-gateway");
    assert_eq!(
        worker("pigeon-ci-gateway")["deploy_job"],
        "deploy-ci-gateway"
    );

    // Durable Objects: each class under its host; a binding with `script_name` only reaches it.
    let owner = |w: &str, binding: &str| {
        worker(w)["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["binding"] == binding)
            .map(|o| o["owner"].as_str().unwrap().to_string())
    };
    for (w, binding, host) in [
        ("pigeon-platform", "CI_SCHEDULER", "pigeon-ci-gateway"),
        ("pigeon-platform", "MODEL_JOBS", "pigeon-model-gateway"),
        ("pigeon-platform", "CI_RUNNER", "pigeon-platform"),
        ("pigeon-ci-gateway", "CI_RUNNER", "pigeon-platform"),
        ("pigeon-ai-agents", "AI_AGENT_RUNS", "pigeon-ai-agents"),
    ] {
        assert_eq!(owner(w, binding).as_deref(), Some(host), "{w} {binding}");
    }
    // Core's declared bindings are all used somewhere it is built from.
    let unused = strs(&model["resources"]["unused"]);
    for linked in ["CI_RUNNER", "CI_SCHEDULER", "DIRECTORY", "LANDER"] {
        assert!(
            !unused.contains(&linked.to_string()),
            "{linked} is not unused: {unused:?}"
        );
    }
    // Whether a binding is used is read from every crate the Worker is built from, as its map
    // entry lists them: one named only in a library core links is used; one named only in a
    // crate core does not link is not.
    {
        let map = "version = 1\n[docs]\npaths = []\n[shared]\npaths = []\n[[worker]]\nname = \"core\"\nscript = \"pigeon-platform\"\ndir = \"src/platform\"\npaths = [\"src/platform/*\", \"src/lib/*\"]\ntest_job = \"test\"\ndeploy_job = \"deploy\"\n";
        let toml = "name = \"pigeon-platform\"\n\n[[secrets_store_secrets]]\nbinding = \"IN_LIB\"\nstore_id = \"s\"\nsecret_name = \"IN_LIB\"\n\n[[secrets_store_secrets]]\nbinding = \"ELSEWHERE\"\nstore_id = \"s\"\nsecret_name = \"ELSEWHERE\"\n";
        let files = [
            ("ci/workers.toml", map),
            ("src/platform/wrangler.toml", toml),
            ("src/platform/src/lib.rs", "pub fn serve() {}\n"),
            ("src/lib/src/lib.rs", "pub const KEY: &str = \"IN_LIB\";\n"),
            (
                "src/other/src/lib.rs",
                "pub const KEY: &str = \"ELSEWHERE\";\n",
            ),
        ];
        let sources: Vec<Source> = files
            .iter()
            .map(|(path, text)| Source { path, text })
            .collect();
        let none: Vec<Box<dyn Capability>> = Vec::new();
        let hosted = Hosted {
            worker: "pigeon-platform",
            capabilities: &none,
            sources: &files,
        };
        let model = serde_json::to_value(describe(&sources, &hosted)).unwrap();
        let unused = strs(&model["resources"]["unused"]);
        assert!(!unused.contains(&"IN_LIB".to_string()), "{unused:?}");
        assert!(unused.contains(&"ELSEWHERE".to_string()), "{unused:?}");
    }
    let objects = strs(&model["resources"]["objects"]);
    for want in [
        "CI_SCHEDULER (CiScheduler)",
        "MODEL_JOBS (ModelJobs)",
        "AI_AGENT_RUNS (AiAgentRuns)",
        "SANDBOXES (Sandbox)",
    ] {
        assert!(objects.iter().any(|o| o == want), "{want} is drawn");
    }
    assert_eq!(
        objects
            .iter()
            .filter(|o| o.starts_with("CI_RUNNER"))
            .count(),
        1,
        "CiRunner is drawn once, under core"
    );
    assert!(
        strs(&model["resources"]["containers"])
            .iter()
            .any(|c| c.starts_with("Sandbox (sandbox: pigeon-ai-agent-sandbox@sha256:"))
    );
    assert!(strs(&worker("pigeon-ai-agents")["containers"]).contains(&"Sandbox".into()));

    // Links: core's bindings, each other Worker's PLATFORM, and the cross-Worker objects.
    let links: Vec<(&str, &str, &str)> = model["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["from"].as_str().unwrap(),
                l["to"].as_str().unwrap(),
                l["via"].as_str().unwrap(),
            )
        })
        .collect();
    let has = |from: &str, to: &str, via: &str| links.contains(&(from, to, via));
    for (binding, to) in [
        ("SITES", "pigeon-sites"),
        ("MODELS", "pigeon-model-gateway"),
        ("CI", "pigeon-ci-gateway"),
        ("AI_AGENTS", "pigeon-ai-agents"),
    ] {
        assert!(has("pigeon-platform", to, binding), "core binds {binding}");
    }
    for from in [
        "pigeon-sites",
        "pigeon-model-gateway",
        "pigeon-ci-gateway",
        "pigeon-proxy",
        "pigeon-ai-agents",
    ] {
        assert!(has(from, "pigeon-platform", "PLATFORM"), "{from}: PLATFORM");
    }
    assert!(has(
        "pigeon-platform",
        "pigeon-ci-gateway",
        "CI_SCHEDULER (CiScheduler)"
    ));
    assert!(has(
        "pigeon-ci-gateway",
        "pigeon-platform",
        "CI_RUNNER (CiRunner)"
    ));

    // Queues, secrets, the proxy host and externals.
    let queues = worker("pigeon-ci-gateway")["queues"].to_string();
    assert!(queues.contains("pigeon-ci-events") && queues.contains("produces"));
    let sites_secrets = strs(&worker("pigeon-sites")["secrets"]);
    assert!(
        sites_secrets.contains(&"CALLER_KEY_OWN".into()),
        "{sites_secrets:?}"
    );
    assert!(
        sites_secrets.contains(&"SITE_KEY".into()),
        "{sites_secrets:?}"
    );
    assert!(
        !sites_secrets.contains(&"CALLER_KEY".into()),
        "{sites_secrets:?}"
    );
    assert!(strs(&worker("pigeon-ci-gateway")["secrets"]).contains(&"BUILDKITE_API_TOKEN".into()));
    assert!(!strs(&worker("pigeon-sites")["secrets"]).contains(&"CF_PARENT_TOKEN".into()));
    assert!(strs(&worker("pigeon-platform")["secrets"]).contains(&"CF_PARENT_TOKEN".into()));
    let host = model["hostnames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["host"] == "proxy.pigeon.dev")
        .unwrap();
    assert_eq!(host["worker"], "pigeon-proxy");
    let externals: Vec<&str> = model["externals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(externals, ["AI Gateway", "Buildkite"]);
    assert!(strs(&worker("pigeon-platform")["tools"]).contains(&"cloud_status".into()));
    assert!(drawing.contains("Buildkite"));
    // The drawing names every link's binding and every external, in both views.
    let public_drawing = &built(&hosted).public_drawing;
    for view in [drawing, public_drawing] {
        for binding in ["SITES", "MODELS", "CI", "AI_AGENTS", "PLATFORM"] {
            assert!(view.contains(binding), "{binding} labels an arrow");
        }
        for name in &externals {
            assert!(view.contains(name), "{name} is drawn");
        }
    }

    // Nothing secret or personal: not the account, the Secrets Store, or the App's client id.
    let core =
        Wrangler::read(&std::fs::read_to_string(root.join("src/platform/wrangler.toml")).unwrap());
    let text = format!("{model}{drawing}");
    for var in [
        "CF_ACCOUNT_ID",
        "CF_SECRETS_STORE_ID",
        "GITHUB_APP_CLIENT_ID",
        "GITHUB_APP_ID",
    ] {
        assert!(
            !text.contains(core.vars[var].as_str()),
            "{var} is not drawn"
        );
    }

    // The public view: nothing from any Worker's [vars], the account or the Secrets Store, no
    // email address, and none of the Access token names or external details.
    let shown = public(&described);
    let shown_text = format!(
        "{}{}",
        serde_json::to_string(&shown).unwrap(),
        built(&hosted).public_drawing
    );
    let mut secret: Vec<String> = vec!["fake-token".into(), "secret-detail".into()];
    for w in map.platform_workers() {
        let toml = std::fs::read_to_string(root.join(&w.dir).join("wrangler.toml")).unwrap();
        secret.extend(Wrangler::read(&toml).vars.values().cloned());
        for line in toml.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if matches!(key.trim(), "account_id" | "store_id") {
                secret.push(value.trim().trim_matches('"').to_string());
            }
        }
    }
    // The zone and its hostnames are vars too, and are public by design: the drawing is of them.
    let zone = shown.resources.zone.clone().unwrap();
    for value in secret
        .iter()
        .filter(|v| !v.is_empty() && **v != zone && !v.ends_with(&format!(".{zone}")))
    {
        assert!(
            !shown_text.contains(value.as_str()),
            "{value} is not public"
        );
    }
    for (at, _) in shown_text.match_indices('@') {
        let before = shown_text[..at].chars().next_back().unwrap_or(' ');
        let after: String = shown_text[at + 1..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        assert!(
            !(before.is_alphanumeric() && after.contains('.')),
            "an email shape near {after}"
        );
    }
    let hosts: Vec<&str> = shown.hostnames.iter().map(|h| h.host.as_str()).collect();
    assert!(hosts.contains(&"fake.pigeon.dev"), "{hosts:?}");
    assert!(!hosts.contains(&"elsewhere.example.net"), "off the zone");
    assert!(shown.hostnames.iter().any(|h| h.behind_access));
    assert!(text.contains("secret-detail") && text.contains("fake-token"));
    assert!(shown.resources.repos.is_empty() && shown.resources.mirrors.is_empty());

    // Without the map, the hosting Worker is still drawn, alone.
    let alone: Vec<Source> = sources
        .iter()
        .filter(|s| s.path != "ci/workers.toml")
        .map(|s| Source {
            path: s.path,
            text: s.text,
        })
        .collect();
    let fallback = serde_json::to_value(describe(&alone, &hosted)).unwrap();
    assert_eq!(fallback["workers"].as_array().unwrap().len(), 1);

    // The memo is kept while the capabilities stay, and rebuilt when they change.
    let first = built(&hosted);
    assert!(std::ptr::eq(first, built(&hosted)), "kept while unchanged");
    let fewer: Vec<Box<dyn Capability>> = vec![Box::new(Architecture)];
    let smaller = Hosted {
        worker: "pigeon-platform",
        capabilities: &fewer,
        sources: &paths,
    };
    let second = built(&smaller);
    assert!(
        !std::ptr::eq(first, second),
        "rebuilt for other capabilities"
    );
    assert!(first.page.contains("ci_status") || first.model.to_string().contains("ci_status"));
    assert!(!second.model.to_string().contains("ci_status"));
}

/// The record's `observability` toggle adds Metrics, on home as on a linked instance, and no Cost
/// area: Cost was retired when the timeline's summary took it over (docs/plans/console-timeline.md,
/// phase 8). The hosted observability capability declares no console sections of its own. The
/// console's routes and redirects are checked in `console_decommissioned` (console.rs).
#[test]
fn core_console_cost_views() {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::instances::record::Instance;
    use pigeon_capabilities::observability::{Observability, instance::instance_tools};
    use pigeon_core::lanes::Map;

    let o = Observability {
        map: Map {
            docs: vec![],
            shared: vec![],
            checks: vec![],
            core_first: None,
            workers: vec![],
        },
    };
    assert!(o.sections().is_empty());

    let views = |record: Value| -> Vec<String> {
        let record: Instance = serde_json::from_value(record).unwrap();
        instance_tools(&record)
            .unwrap()
            .views
            .iter()
            .map(|v| format!("{}/{}", v.area, v.id))
            .collect()
    };
    let home = |observability: &str| {
        json!({
            "id": "example/platform", "title": "Example", "account": { "kind": "home" },
            "zones": ["example.com"], "observability": { "state": observability },
            "worker": "example-platform"
        })
    };
    assert_eq!(views(home("enabled")), ["metrics/workers"]);
    assert!(views(home("disabled")).is_empty());
    let mut unset = home("enabled");
    unset.as_object_mut().unwrap().remove("observability");
    assert!(views(unset).is_empty());
    let linked = json!({
        "id": "docs", "title": "Docs", "account": { "kind": "linked", "account_id": "a1" },
        "observability": { "state": "enabled" }, "worker": "docs-worker"
    });
    assert_eq!(views(linked), ["metrics/workers"]);
}

/// 2026-11-24T06:00:00Z in milliseconds since the epoch.
const TOKEN_NOW_MS: i64 = 1_795_500_000_000;

/// Runs a future that never waits to its end, with no runtime.
pub(crate) fn token_block_on<F: std::future::Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// A token list with a cap, a page size, failing deletes and a record of deletes.
pub(crate) struct MockTokens {
    pub(crate) tokens: std::cell::RefCell<Vec<pigeon_core::tokens::Listed>>,
    cap: usize,
    page_size: usize,
    pub(crate) fail_delete: Vec<&'static str>,
    pub(crate) deleted: std::cell::RefCell<Vec<String>>,
    next: std::cell::Cell<u32>,
    pub(crate) attempts: std::cell::Cell<u32>,
    /// While set, listing the tokens fails.
    fail_list: std::cell::Cell<bool>,
    /// List pages asked for, each one a Cloudflare API call.
    pub(crate) list_calls: std::cell::Cell<u32>,
    lose_create_response: std::cell::Cell<bool>,
    suspend_create: std::cell::Cell<bool>,
}

impl MockTokens {
    pub(crate) fn new(cap: usize, page_size: usize) -> Self {
        Self {
            tokens: Default::default(),
            cap,
            page_size,
            fail_delete: Vec::new(),
            deleted: Default::default(),
            next: std::cell::Cell::new(100),
            attempts: std::cell::Cell::new(0),
            fail_list: std::cell::Cell::new(false),
            list_calls: std::cell::Cell::new(0),
            lose_create_response: std::cell::Cell::new(false),
            suspend_create: std::cell::Cell::new(false),
        }
    }

    fn add(&self, id: &str, name: &str, expires_on: Option<&str>, status: &str) {
        self.tokens.borrow_mut().push(pigeon_core::tokens::Listed {
            id: id.into(),
            name: name.into(),
            expires_on: expires_on.map(Into::into),
            status: status.into(),
        });
    }
}

impl pigeon_core::tokens::TokenApi for MockTokens {
    async fn list(&self, page: u32) -> worker::Result<Vec<pigeon_core::tokens::Listed>> {
        self.list_calls.set(self.list_calls.get() + 1);
        if self.fail_list.get() {
            return Err(worker::Error::RustError("list refused".into()));
        }
        let from = (page as usize - 1) * self.page_size;
        Ok(self
            .tokens
            .borrow()
            .iter()
            .skip(from)
            .take(self.page_size)
            .cloned()
            .collect())
    }

    async fn create(&self, body: &Value) -> worker::Result<pigeon_core::tokens::Minted> {
        self.attempts.set(self.attempts.get() + 1);
        if self.tokens.borrow().len() >= self.cap {
            return Err(worker::Error::RustError(
                r#"/accounts/acct/tokens: 400: [{"code":1001,"message":"Quota limit exceeded. You can create no more than 500 tokens"}]"#
                    .into(),
            ));
        }
        let n = self.next.get();
        self.next.set(n + 1);
        let id = format!("t{n}");
        let expires_on = body["expires_on"].as_str().unwrap_or_default();
        self.add(
            &id,
            body["name"].as_str().unwrap_or_default(),
            Some(expires_on),
            "active",
        );
        if self.suspend_create.get() {
            std::future::pending::<()>().await;
        }
        if self.lose_create_response.get() {
            return Err(worker::Error::RustError("create response timed out".into()));
        }
        Ok(pigeon_core::tokens::Minted {
            id,
            value: "v".into(),
            expires_on: expires_on.into(),
        })
    }

    async fn delete(&self, id: &str) -> worker::Result<()> {
        if self.fail_delete.contains(&id) {
            return Err(worker::Error::RustError("delete refused".into()));
        }
        self.tokens.borrow_mut().retain(|t| t.id != id);
        self.deleted.borrow_mut().push(id.into());
        Ok(())
    }
}

#[test]
fn core_token_minted_names() {
    use pigeon_core::tokens::{minted, name};
    let t = "2026-11-24T05:04:00Z";
    for (n, purpose) in [
        (format!("pigeon:worker-workers_ai:{t}"), "worker-workers_ai"),
        (format!("pigeon:upload worker:{t}"), "upload worker"),
        (format!("pigeon:artifacts:{t}"), "artifacts"),
    ] {
        assert_eq!(minted(&n), Some(purpose), "{n}");
    }
    assert_eq!(name("artifacts", t), format!("pigeon:artifacts:{t}"));
    assert_eq!(minted(&name("a b", t)), Some("a b"));
    for n in [
        "",
        "pigeon:",
        "pigeon:x",
        "pigeon:x:notatime",
        "my-own-token",
        "pigeon::2026-11-24T05:04:00Z",
        "pigeon:a:b:2026-11-24T05:04:00Z",
        "pigeon:x:2026-11-24T05:04:00Z-suffix",
        "pigeon:x:2026-11-24T05:04:00.000Z",
        "pigeon:x:2026-11-24 05:04:00Z",
        "pigeon:x:2026-11-24T05:04:00",
        "x:pigeon:x:2026-11-24T05:04:00Z",
        "pigeon:é:2026-11-24T05:04:00Z",
    ] {
        // The multi-byte purpose is a valid name; every other entry is not.
        if n.contains('é') {
            assert_eq!(minted(n), Some("é"));
        } else {
            assert_eq!(minted(n), None, "{n}");
        }
    }
}

#[test]
fn core_token_sweep_plan_and_counts() {
    use pigeon_core::tokens::{sweep, sweep_plan};
    let mock = MockTokens::new(500, 50);
    mock.add(
        "t1",
        "pigeon:a:2026-11-24T04:00:00Z",
        Some("2026-11-24T05:00:00Z"),
        "active",
    );
    mock.add(
        "t2",
        "pigeon:a:2026-11-24T05:50:00Z",
        Some("2026-11-24T06:05:00Z"),
        "active",
    );
    mock.add("t3", "pigeon:a:2026-11-24T04:00:00Z", None, "active");
    mock.add(
        "t4",
        "my-own-token",
        Some("2020-01-01T00:00:00Z"),
        "expired",
    );
    mock.add("t5", "pigeon:b:2026-11-24T04:00:00Z", None, "expired");
    mock.add(
        "t6",
        "pigeon:b:2026-11-24T04:00:00Z",
        Some("2026-11-24T05:59:59.500Z"),
        "active",
    );
    assert_eq!(
        sweep_plan(&mock.tokens.borrow(), TOKEN_NOW_MS),
        ["t1", "t5", "t6"]
    );
    let report = token_block_on(sweep(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!(report.deleted, 3);
    assert_eq!(report.kept_pigeon, 2);
    assert_eq!(report.skipped_other, 1);
    assert!(report.failed.is_empty());
    assert_eq!(*mock.deleted.borrow(), ["t1", "t5", "t6"]);
}

#[test]
fn core_token_sweep_goes_on_after_a_failed_delete() {
    let mut mock = MockTokens::new(500, 50);
    mock.fail_delete = vec!["t1"];
    for id in ["t1", "t2", "t3"] {
        mock.add(
            id,
            "pigeon:a:2026-11-24T04:00:00Z",
            Some("2026-11-24T05:00:00Z"),
            "active",
        );
    }
    let report = token_block_on(pigeon_core::tokens::sweep(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!(report.deleted, 2);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "t1");
    assert_eq!(*mock.deleted.borrow(), ["t2", "t3"]);
}

#[test]
fn core_token_sweep_pages_through_the_list() {
    let mock = MockTokens::new(500, 2);
    for i in 0..7 {
        let name = if i % 2 == 0 {
            "pigeon:a:2026-11-24T04:00:00Z"
        } else {
            "other"
        };
        mock.add(
            &format!("t{i}"),
            name,
            Some("2026-11-24T05:00:00Z"),
            "active",
        );
    }
    let report = token_block_on(pigeon_core::tokens::sweep(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!((report.deleted, report.skipped_other), (4, 3));
}

#[test]
fn core_token_sweep_frees_the_quota() {
    use pigeon_core::tokens::{TokenApi, name, sweep};
    let mock = MockTokens::new(3, 2);
    for id in ["t1", "t2", "t3"] {
        mock.add(
            id,
            "pigeon:a:2026-11-24T04:00:00Z",
            Some("2026-11-24T05:00:00Z"),
            "active",
        );
    }
    let body = json!({
        "name": name("a", "2026-11-24T06:00:00Z"),
        "expires_on": "2026-11-24T07:00:00Z",
    });
    let err = token_block_on(mock.create(&body))
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains("1001") && err.contains("Quota limit exceeded"),
        "{err}"
    );
    let report = token_block_on(sweep(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!(report.deleted, 3);
    let made = token_block_on(mock.create(&body)).unwrap();
    assert_eq!(made.expires_on, "2026-11-24T07:00:00Z");
    // The new token is live, so a second sweep keeps it.
    let report = token_block_on(sweep(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!((report.deleted, report.kept_pigeon), (0, 1));
}

/// Polls two futures together, as a Durable Object's interleaved requests would run, until both
/// are ready.
fn token_join2<A: std::future::Future, B: std::future::Future>(
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    use std::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    let (mut ra, mut rb) = (None, None);
    for _ in 0..1000 {
        if ra.is_none()
            && let Poll::Ready(v) = a.as_mut().poll(&mut cx)
        {
            ra = Some(v);
        }
        if rb.is_none()
            && let Poll::Ready(v) = b.as_mut().poll(&mut cx)
        {
            rb = Some(v);
        }
        if ra.is_some() && rb.is_some() {
            return (ra.take().unwrap(), rb.take().unwrap());
        }
    }
    panic!("the futures did not finish");
}

/// The body a mint would send: a name and an expiry 15 minutes on.
fn token_body(expires_on: &str) -> worker::Result<Value> {
    Ok(json!({
        "name": pigeon_core::tokens::name("worker-ai_gateway", "2026-11-24T06:00:00Z"),
        "expires_on": expires_on,
    }))
}

const TOKEN_EXPIRY: &str = "2026-11-24T06:15:00Z";

/// A lease key and caller hash for user `user` acting for nobody, with `permissions`.
fn token_keys(user: &str, permissions: &[&str]) -> (String, String) {
    use pigeon_capabilities::ledger::{caller_hash, lease_key};
    let caller = caller_hash(user, None);
    (lease_key(&caller, permissions), caller)
}

fn token_lease(
    ledger: &pigeon_capabilities::ledger::Ledger<impl pigeon_capabilities::ledger::Store>,
    api: &MockTokens,
    keys: &(String, String),
    now_ms: i64,
) -> worker::Result<pigeon_capabilities::ledger::Lease> {
    token_block_on(ledger.lease(
        api,
        &pigeon_capabilities::ledger::LeaseRequest {
            key: &keys.0,
            caller: &keys.1,
            purpose: "worker-ai_gateway",
            ttl_secs: 900,
        },
        now_ms,
        async || token_body(TOKEN_EXPIRY),
    ))
}

fn token_mints(api: &MockTokens) -> u32 {
    api.next.get() - 100
}

#[test]
fn core_token_ledger_two_leases_mint_once() {
    use pigeon_capabilities::ledger::{Ledger, lease_key};
    let (api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    let keys = token_keys("u1", &["A", "B"]);
    let a = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    let b = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS + 60_000).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.expires_at, TOKEN_NOW_MS + 900_000);
    assert_eq!(token_mints(&api), 1);
    // The order and repeats of the permissions do not change the key.
    assert_eq!(
        lease_key("c", &["B", "A", "A"]),
        lease_key("c", &["A", "B"])
    );
    assert_eq!(ledger.rows().len(), 1);
}

#[test]
fn core_token_ledger_other_caller_or_set_mints_apart() {
    use pigeon_capabilities::ledger::{Ledger, caller_hash, lease_key};
    let (api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    let one = token_keys("u1", &["A"]);
    let other_caller = token_keys("u2", &["A"]);
    let other_set = token_keys("u1", &["A", "B"]);
    let a = token_lease(&ledger, &api, &one, TOKEN_NOW_MS).unwrap();
    let b = token_lease(&ledger, &api, &other_caller, TOKEN_NOW_MS).unwrap();
    let c = token_lease(&ledger, &api, &other_set, TOKEN_NOW_MS).unwrap();
    assert_eq!(token_mints(&api), 3);
    assert!(a.id != b.id && a.id != c.id && b.id != c.id);
    // Acting for a person is part of the caller.
    assert!(caller_hash("u1", Some("p")) != caller_hash("u1", None));
    assert!(lease_key(&caller_hash("u1", Some("p")), &["A"]) != one.0);
}

#[test]
fn core_token_ledger_a_nearly_expired_lease_mints_anew() {
    use pigeon_capabilities::ledger::Ledger;
    let (api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    let keys = token_keys("u1", &["A"]);
    let first = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    // 300 s left is still handed out; 299 s is not.
    let still = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS + 600_000).unwrap();
    assert_eq!(still.id, first.id);
    let next = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS + 601_000).unwrap();
    assert!(next.id != first.id);
    assert_eq!(token_mints(&api), 2);
    // The replaced token is left to expire: a taker may still be using it.
    assert!(api.deleted.borrow().is_empty());
    assert!(ledger.holds(&next.id) && ledger.holds(&first.id));
}

#[test]
fn core_token_ledger_concurrent_leases_mint_once() {
    use pigeon_capabilities::ledger::{LeaseRequest, Ledger};
    let (api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    let keys = token_keys("u1", &["A"]);
    let ask = async || {
        ledger
            .lease(
                &api,
                &LeaseRequest {
                    key: &keys.0,
                    caller: &keys.1,
                    purpose: "worker-ai_gateway",
                    ttl_secs: 900,
                },
                TOKEN_NOW_MS,
                async || {
                    // Wait once, as a network call does, so the other lease runs meanwhile.
                    let mut yielded = false;
                    std::future::poll_fn(|cx| {
                        if yielded {
                            return std::task::Poll::Ready(());
                        }
                        yielded = true;
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    })
                    .await;
                    token_body(TOKEN_EXPIRY)
                },
            )
            .await
    };
    let (a, b) = token_join2(ask(), ask());
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(token_mints(&api), 1);
}

#[test]
fn core_token_ledger_an_orphan_row_is_revoked_and_replaced() {
    use pigeon_capabilities::ledger::{Ledger, Row};
    let api = MockTokens::new(500, 50);
    let keys = token_keys("u1", &["A"]);
    let name = "pigeon:worker-ai_gateway:2026-11-24T05:50:00Z";
    api.add("t50", name, Some(TOKEN_EXPIRY), "active");
    // The object restarted: a row, and no value in memory.
    let orphan = Row {
        id: "t50".into(),
        key: keys.0.clone(),
        name: name.into(),
        purpose: "worker-ai_gateway".into(),
        expires_at: TOKEN_NOW_MS + 600_000,
        caller: keys.1.clone(),
        released: false,
        created_at: None,
    };
    let ledger = Ledger::new((), vec![orphan]);
    let got = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    assert_eq!(got.id, "t100");
    assert_eq!(*api.deleted.borrow(), ["t50"]);
    assert_eq!(ledger.rows().len(), 1);
    assert_eq!(ledger.rows()[0].id, "t100");
}

#[test]
fn core_token_ledger_a_quota_error_sweeps_once_and_retries_once() {
    use pigeon_capabilities::ledger::Ledger;
    // Full of expired pigeon tokens: the sweep frees room and the retry works.
    let api = MockTokens::new(2, 50);
    let mut rows = Vec::new();
    for id in ["t1", "t2"] {
        let mut row = gauge_row(id, TOKEN_NOW_MS - 1, false, None);
        row.name = "pigeon:a:2026-11-24T04:00:00Z".into();
        rows.push(row);
        api.add(
            id,
            "pigeon:a:2026-11-24T04:00:00Z",
            Some("2026-11-24T05:00:00Z"),
            "active",
        );
    }
    let ledger = Ledger::new((), rows);
    let keys = token_keys("u1", &["A"]);
    let got = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    assert_eq!(got.id, "t100");
    assert_eq!(api.attempts.get(), 2);
    assert_eq!(*api.deleted.borrow(), ["t1", "t2"]);

    // Full of live tokens: one retry, then the error comes back unchanged in meaning.
    let (api, ledger) = (MockTokens::new(1, 50), Ledger::new((), Vec::new()));
    api.add(
        "t1",
        "pigeon:a:2026-11-24T05:59:00Z",
        Some(TOKEN_EXPIRY),
        "active",
    );
    let err = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS)
        .unwrap_err()
        .to_string();
    assert!(err.contains(pigeon_core::tokens::CAPACITY_ERROR), "{err}");
    assert_eq!(api.attempts.get(), 2);
    assert!(ledger.rows().is_empty());
}

#[test]
fn core_token_ledger_capacity_counts_external_tokens_and_sweeps_only_owned_rows() {
    use pigeon_capabilities::ledger::Ledger;
    let api = MockTokens::new(500, 3);
    for i in 0..9 {
        api.add(&format!("external{i}"), "outside", None, "active");
    }
    api.add(
        "lookalike",
        "pigeon:a:2026-11-24T04:00:00Z",
        Some("2026-11-24T05:00:00Z"),
        "expired",
    );
    let ledger = Ledger::new((), Vec::new());
    ledger.ceiling_set(10).unwrap();
    let error = token_lease(&ledger, &api, &token_keys("u1", &["A"]), TOKEN_NOW_MS).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(pigeon_core::tokens::CAPACITY_ERROR)
    );
    assert_eq!(api.attempts.get(), 0);
    assert!(api.deleted.borrow().is_empty());
    let gauge = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((gauge.live, gauge.account_total), (0, Some(10)));
    assert_eq!(gauge.last_sweep_succeeded_at_ms, Some(TOKEN_NOW_MS));
}

#[test]
fn core_token_ledger_charges_each_new_mint_against_the_cached_total() {
    use pigeon_capabilities::ledger::Ledger;
    let api = MockTokens::new(500, 50);
    for i in 0..9 {
        api.add(&format!("external{i}"), "outside", None, "active");
    }
    let ledger = Ledger::new((), Vec::new());
    ledger.ceiling_set(10).unwrap();
    let keys = token_keys("u1", &["A"]);
    let first = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    let gauge = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((gauge.live, gauge.account_total), (1, Some(9)));
    // A cache hit for an existing lease does not consume an additional slot.
    assert_eq!(
        token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap(),
        first
    );
    let other = token_keys("u2", &["A"]);
    assert!(token_lease(&ledger, &api, &other, TOKEN_NOW_MS).is_err());
    assert_eq!(api.attempts.get(), 1);

    api.fail_list.set(true);
    let later = TOKEN_NOW_MS + 16_000;
    assert!(token_lease(&ledger, &api, &other, later).is_err());
    assert_eq!(api.attempts.get(), 1);
    let gauge = token_block_on(ledger.gauge(&api, later)).unwrap();
    assert_eq!(gauge.account_total, None);
}

#[test]
fn core_token_ledger_recovers_an_ambiguous_create_across_restart() {
    use pigeon_capabilities::ledger::Ledger;
    let api = MockTokens::new(500, 50);
    let ledger = Ledger::new((), Vec::new());
    let keys = token_keys("u1", &["A"]);

    api.lose_create_response.set(true);
    assert!(token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).is_err());
    assert_eq!(ledger.rows().len(), 1);
    assert_eq!(api.tokens.borrow().len(), 1);
    api.lose_create_response.set(false);

    let restarted = Ledger::new((), ledger.rows());
    let gauge = token_block_on(restarted.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((gauge.live, gauge.account_total), (1, Some(1)));
    let reaped = token_block_on(restarted.reap(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((reaped.deleted, reaped.forgotten), (1, 1));
    assert!(restarted.rows().is_empty());
    assert!(api.tokens.borrow().is_empty());

    // Cancellation or eviction after POST behaves the same way, even without a response error.
    api.suspend_create.set(true);
    {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        let request = pigeon_capabilities::ledger::LeaseRequest {
            key: &keys.0,
            caller: &keys.1,
            purpose: "worker-ai_gateway",
            ttl_secs: 900,
        };
        let mut mint =
            std::pin::pin!(
                restarted.lease(&api, &request, TOKEN_NOW_MS, async || token_body(
                    TOKEN_EXPIRY
                ))
            );
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(mint.as_mut().poll(&mut context), Poll::Pending));
        assert_eq!(restarted.rows().len(), 1);
        assert_eq!(api.tokens.borrow().len(), 1);
    }
    let reaped = token_block_on(restarted.reap(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!(reaped.deleted, 1);
    assert!(api.tokens.borrow().is_empty());
}

#[test]
fn core_token_ledger_failed_storage_commit_attempts_cleanup() {
    use pigeon_capabilities::ledger::{Ledger, Row, Store};
    struct RejectMinted;
    impl Store for RejectMinted {
        fn save(&self, row: &Row) -> worker::Result<()> {
            if row.id.starts_with("pending:") {
                Ok(())
            } else {
                Err(worker::Error::RustError("store unavailable".into()))
            }
        }
        fn remove(&self, _id: &str) -> worker::Result<()> {
            Ok(())
        }
    }
    let api = MockTokens::new(500, 50);
    let ledger = Ledger::new(RejectMinted, Vec::new());
    assert!(token_lease(&ledger, &api, &token_keys("u1", &["A"]), TOKEN_NOW_MS).is_err());
    assert_eq!(*api.deleted.borrow(), ["t100"]);
    assert!(ledger.rows().is_empty());
}

#[test]
fn core_token_transient_cleanup_retries_failed_revocation_and_checks_sweep_time() {
    use pigeon_capabilities::ledger::Ledger;
    let mut api = MockTokens::new(500, 50);
    let ledger = Ledger::new((), Vec::new());
    let token = token_block_on(ledger.mint_transient(
        &api,
        "artifacts",
        900,
        TOKEN_NOW_MS,
        token_body(TOKEN_EXPIRY).unwrap(),
    ))
    .unwrap();
    let later = TOKEN_NOW_MS + 1_000;
    // A transient call can still be active after the ledger restarts.
    let ledger = Ledger::new((), ledger.rows());
    assert_eq!(token_block_on(ledger.reap(&api, later)).unwrap().deleted, 0);
    api.fail_delete = vec!["t100"];
    assert!(token_block_on(ledger.revoke_transient(&api, &token.id)).is_err());
    assert!(ledger.rows()[0].released);
    let after_failure = later + 1_000;
    assert_eq!(
        token_block_on(ledger.reap(&api, after_failure))
            .unwrap()
            .failed,
        1
    );
    let gauge = token_block_on(ledger.gauge(&api, after_failure)).unwrap();
    assert_eq!(gauge.last_sweep_succeeded_at_ms, Some(later));
    assert_eq!((gauge.live, gauge.account_total), (1, Some(1)));
    api.fail_delete.clear();
    assert_eq!(
        token_block_on(ledger.reap(&api, after_failure))
            .unwrap()
            .deleted,
        1
    );
    assert!(ledger.rows().is_empty());
    let gauge = token_block_on(ledger.gauge(&api, after_failure)).unwrap();
    assert_eq!(gauge.last_sweep_succeeded_at_ms, Some(after_failure));
    assert_eq!((gauge.live, gauge.account_total), (0, Some(0)));
}

/// The account's API budget: a transient token is one create and one delete. The account is
/// listed once for the count, not again after each revoke, and the every-minute sweep lists it
/// only when the count is five minutes old or a reservation needs matching.
#[test]
fn core_token_ledger_spends_few_api_calls_per_mint_and_sweep() {
    use pigeon_capabilities::ledger::{ACCOUNT_CACHE_MS, Ledger};
    let api = MockTokens::new(500, 50);
    // 90 tokens, as the account has: one list is three pages.
    for i in 0..90 {
        api.add(&format!("x{i}"), "outside", None, "active");
    }
    let ledger = Ledger::new((), Vec::new());
    let mint = |at: i64| {
        let token = token_block_on(ledger.mint_transient(
            &api,
            "observability",
            300,
            at,
            token_body(TOKEN_EXPIRY).unwrap(),
        ))
        .unwrap();
        token_block_on(ledger.revoke_transient(&api, &token.id)).unwrap();
    };
    mint(TOKEN_NOW_MS);
    assert_eq!(api.list_calls.get(), 3);
    for n in 1..=10 {
        mint(TOKEN_NOW_MS + n * 1_000);
    }
    // Ten more mints and revokes: no list.
    assert_eq!(api.list_calls.get(), 3);
    assert_eq!((api.attempts.get(), api.deleted.borrow().len()), (11, 11));
    assert!(ledger.rows().is_empty());
    // The count followed every create and delete.
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS + 20_000)).unwrap();
    assert_eq!(g.account_total, Some(90));
    assert_eq!(api.list_calls.get(), 3);

    // A sweep with nothing to reconcile and a fresh count lists nothing, and still succeeds.
    let r = token_block_on(ledger.reap(&api, TOKEN_NOW_MS + 60_000)).unwrap();
    assert_eq!(r, Default::default());
    assert_eq!(api.list_calls.get(), 3);
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS + 60_000)).unwrap();
    assert_eq!(g.last_sweep_succeeded_at_ms, Some(TOKEN_NOW_MS + 60_000));
    // Once the count is older than the cache, the sweep lists once: one list, not two.
    let later = TOKEN_NOW_MS + ACCOUNT_CACHE_MS + 1_000;
    token_block_on(ledger.reap(&api, later)).unwrap();
    assert_eq!(api.list_calls.get(), 6);
    let g = token_block_on(ledger.gauge(&api, later)).unwrap();
    assert_eq!((g.account_total, g.as_of_ms), (Some(90), later));
    assert_eq!(api.list_calls.get(), 6);
}

/// A released row whose revoke failed is deleted by id at the next sweep, without a list, and
/// the count follows.
#[test]
fn core_token_ledger_sweep_deletes_without_listing_and_keeps_the_count() {
    use pigeon_capabilities::ledger::Ledger;
    let mut api = MockTokens::new(500, 50);
    let ledger = Ledger::new((), Vec::new());
    let keys = token_keys("u1", &["A"]);
    let lease = token_lease(&ledger, &api, &keys, TOKEN_NOW_MS).unwrap();
    let lists = api.list_calls.get();
    // `account_total` is the listed records; the new lease is counted on top of them.
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((g.live, g.account_total), (1, Some(0)));
    api.fail_delete = vec!["t100"];
    assert_eq!(token_block_on(ledger.release(&api, &keys.1)).unwrap(), 1);
    assert!(ledger.rows()[0].released);
    api.fail_delete.clear();
    let r = token_block_on(ledger.reap(&api, TOKEN_NOW_MS + 60_000)).unwrap();
    assert_eq!((r.deleted, r.forgotten, r.failed), (1, 1, 0));
    assert_eq!(api.list_calls.get(), lists);
    assert_eq!(*api.deleted.borrow(), [lease.id]);
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS + 60_000)).unwrap();
    assert_eq!((g.live, g.account_total), (0, Some(0)));
    assert_eq!(api.list_calls.get(), lists);
}

#[test]
fn core_token_ledger_release_revokes_one_callers_tokens_only() {
    use pigeon_capabilities::ledger::Ledger;
    let (mut api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    let (a1, a2) = (token_keys("u1", &["A"]), token_keys("u1", &["B"]));
    let b1 = token_keys("u2", &["A"]);
    let t1 = token_lease(&ledger, &api, &a1, TOKEN_NOW_MS).unwrap();
    let t2 = token_lease(&ledger, &api, &a2, TOKEN_NOW_MS).unwrap();
    let t3 = token_lease(&ledger, &api, &b1, TOKEN_NOW_MS).unwrap();
    // A leased token is held: a taker's revoke of it answers `kept`.
    assert!(ledger.holds(&t1.id) && ledger.holds(&t3.id));
    assert!(!ledger.holds("t999"));
    let n = token_block_on(ledger.release(&api, &a1.1)).unwrap();
    assert_eq!(n, 2);
    assert_eq!(*api.deleted.borrow(), [t1.id.clone(), t2.id.clone()]);
    assert!(ledger.holds(&t3.id) && !ledger.holds(&t1.id));
    assert_eq!(ledger.rows().len(), 1);
    // A new lease for the released caller mints again.
    let again = token_lease(&ledger, &api, &a1, TOKEN_NOW_MS).unwrap();
    assert_eq!(again.id, "t103");

    // A revoke that fails leaves the row released and unexpired, for the sweeper.
    api.fail_delete = vec!["t103"];
    let n = token_block_on(ledger.release(&api, &a1.1)).unwrap();
    assert_eq!(n, 1);
    let stuck = ledger
        .rows()
        .into_iter()
        .find(|r| r.id == "t103")
        .expect("the row stays");
    assert!(stuck.released && stuck.expires_at > TOKEN_NOW_MS);
    assert!(!ledger.holds("t103"));
    // The sweeper retries it once the revoke works, and forgets the row.
    api.fail_delete.clear();
    let reaped = token_block_on(ledger.reap(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((reaped.deleted, reaped.forgotten, reaped.failed), (1, 1, 0));
    assert!(ledger.rows().iter().all(|r| r.id != "t103"));
}

#[test]
fn core_token_ledger_reap_keeps_other_names_and_forgets_the_expired() {
    use pigeon_capabilities::ledger::{Ledger, Row};
    let api = MockTokens::new(500, 50);
    let row = |id: &str, name: &str, expires_at: i64, released: bool| Row {
        id: id.into(),
        key: format!("k{id}"),
        name: name.into(),
        purpose: "p".into(),
        expires_at,
        caller: "c".into(),
        released,
        created_at: None,
    };
    let mine = "pigeon:a:2026-11-24T05:00:00Z";
    let ledger = Ledger::new(
        (),
        vec![
            row("t1", mine, TOKEN_NOW_MS + 1000, true),
            row("t2", "my-own-token", TOKEN_NOW_MS + 1000, true),
            row("t3", mine, TOKEN_NOW_MS - 1, false),
            row("t4", mine, TOKEN_NOW_MS + 1000, false),
        ],
    );
    let r = token_block_on(ledger.reap(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((r.deleted, r.forgotten, r.failed), (3, 4, 0));
    // Released, expired, and restarted shared leases are reclaimed. Other names are untouched.
    assert_eq!(*api.deleted.borrow(), ["t1", "t3", "t4"]);
    assert!(ledger.rows().is_empty());
}

/// A ledger row for the gauge scenarios: live until `expires_at`, minted at `created_at`.
fn gauge_row(
    id: &str,
    expires_at: i64,
    released: bool,
    created_at: Option<i64>,
) -> pigeon_capabilities::ledger::Row {
    pigeon_capabilities::ledger::Row {
        id: id.into(),
        key: format!("k{id}"),
        name: "pigeon:a:2026-11-24T05:50:00Z".into(),
        purpose: "p".into(),
        expires_at,
        caller: "c".into(),
        released,
        created_at,
    }
}

#[test]
fn core_token_gauge_arithmetic() {
    use pigeon_capabilities::ledger::{SweepGauge, live_now};
    let last = SweepGauge {
        count: 100,
        at_ms: TOKEN_NOW_MS,
    };
    let later = TOKEN_NOW_MS + 30_000;
    let rows = vec![
        // Minted after the list: counted on top of it.
        gauge_row("a", later + 600_000, false, Some(TOKEN_NOW_MS + 10_000)),
        gauge_row("b", later + 600_000, false, Some(TOKEN_NOW_MS + 20_000)),
        // Minted before the list (or before created_at existed): already in the count.
        gauge_row("c", later + 600_000, false, Some(TOKEN_NOW_MS - 1)),
        gauge_row("d", later + 600_000, false, None),
    ];
    assert_eq!(live_now(Some(&last), &rows, later), 102);
    // Never less than the ledger's live rows: a count of 1 with four live rows reads 4.
    let low = SweepGauge {
        count: 1,
        at_ms: TOKEN_NOW_MS + 60_000,
    };
    assert_eq!(live_now(Some(&low), &rows, later), 4);
    // Released rows still occupy capacity until deletion succeeds.
    let rows = vec![
        gauge_row("e", later + 1000, true, None),
        gauge_row("f", later - 1, false, None),
        gauge_row("g", later + 1000, false, None),
    ];
    assert_eq!(live_now(None, &rows, later), 2);
    assert_eq!(live_now(Some(&low), &rows, later), 2);
}

#[test]
fn core_token_gauge_count_live_counts_only_unexpired_minted_names() {
    let mock = MockTokens::new(500, 2);
    let live = Some("2026-11-24T06:30:00Z");
    let past = Some("2026-11-24T05:00:00Z");
    mock.add("t1", "pigeon:a:2026-11-24T05:00:00Z", live, "active");
    mock.add("t2", "pigeon:b:2026-11-24T05:00:00Z", live, "active");
    mock.add("t3", "pigeon:c:2026-11-24T05:00:00Z", past, "active");
    mock.add("t4", "pigeon:d:2026-11-24T05:00:00Z", live, "expired");
    mock.add("t5", "my-own-token", live, "active");
    mock.add("t6", "pigeon:notatime", live, "active");
    // No expiry: counted as live, like the sweep keeps it.
    mock.add("t7", "pigeon:e:2026-11-24T05:00:00Z", None, "active");
    let n = token_block_on(pigeon_core::tokens::count_live(&mock, TOKEN_NOW_MS)).unwrap();
    assert_eq!(n, 3);
    // Read-only.
    assert!(mock.deleted.borrow().is_empty());
    assert_eq!(mock.tokens.borrow().len(), 7);
}

#[test]
fn core_token_gauge_ceiling_bounds() {
    use pigeon_capabilities::ledger::{DEFAULT_SOFT_CEILING, Ledger, check_ceiling};
    assert_eq!(DEFAULT_SOFT_CEILING, 300);
    assert_eq!(check_ceiling(10), Ok(10));
    assert_eq!(check_ceiling(450), Ok(450));
    for bad in [9, 451, 0, -5, 500] {
        let why = check_ceiling(bad).unwrap_err();
        assert!(
            why.contains("from 10 to 450") && why.contains("hard cap is 500"),
            "{why}"
        );
    }
    let (api, ledger) = (MockTokens::new(500, 50), Ledger::new((), Vec::new()));
    assert!(ledger.ceiling_set(451).is_err());
    assert_eq!(ledger.ceiling_set(120).unwrap(), 120);
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((g.soft_ceiling, g.hard_cap), (120, 500));
}

#[test]
fn core_token_gauge_stale_refresh_and_fallback() {
    use pigeon_capabilities::ledger::{GAUGE_MAX_AGE_MS, Ledger};
    let api = MockTokens::new(500, 50);
    for i in 0..5 {
        api.add(
            &format!("t{i}"),
            "pigeon:a:2026-11-24T05:50:00Z",
            Some("2026-11-24T06:30:00Z"),
            "active",
        );
    }
    let ledger = Ledger::new((), Vec::new());
    // A fresh stored gauge is used as it is, with no list call.
    ledger.gauge_set(2, TOKEN_NOW_MS).unwrap();
    api.fail_list.set(true);
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS + 60_000)).unwrap();
    assert_eq!((g.live, g.source.as_str()), (2, "sweep"));
    // Older than five minutes: refreshed from the list.
    assert_eq!(GAUGE_MAX_AGE_MS, 300_000);
    let refreshed_at = TOKEN_NOW_MS + GAUGE_MAX_AGE_MS + 1_000;
    api.fail_list.set(false);
    let g = token_block_on(ledger.gauge(&api, refreshed_at)).unwrap();
    assert_eq!((g.live, g.source.as_str()), (5, "refreshed"));
    assert_eq!(g.as_of_ms, refreshed_at);
    // Within five minutes of that list, the count stands with no list call.
    api.fail_list.set(true);
    let g = token_block_on(ledger.gauge(&api, refreshed_at + 120_000)).unwrap();
    assert_eq!((g.live, g.account_total), (5, Some(5)));
    // Stale again and the list fails: the stored count, and it says so.
    api.fail_list.set(true);
    let g = token_block_on(ledger.gauge(&api, refreshed_at + GAUGE_MAX_AGE_MS + 1_000)).unwrap();
    assert_eq!((g.live, g.source.as_str()), (5, "stored (refresh failed)"));
    // Nothing stored and the list fails: the ledger's rows alone.
    let fresh = Ledger::new((), vec![gauge_row("x", TOKEN_NOW_MS + 5000, false, None)]);
    let g = token_block_on(fresh.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!(
        (g.live, g.source.as_str()),
        (1, "ledger rows (refresh failed)")
    );
}

#[test]
fn core_token_gauge_full_account_queues_then_sweep_frees_it() {
    use pigeon_ai_agents::Role::Executor;
    use pigeon_ai_agents::object::{Limits, queue_reason};
    use pigeon_capabilities::ledger::Ledger;
    // 500 live tokens: 250 expire at 06:05, 250 at 06:30. The account is at its cap.
    let api = MockTokens::new(500, 50);
    for i in 0..500 {
        let expires = if i < 250 {
            "2026-11-24T06:05:00Z"
        } else {
            "2026-11-24T06:30:00Z"
        };
        api.add(
            &format!("t{i}"),
            "pigeon:a:2026-11-24T05:00:00Z",
            Some(expires),
            "active",
        );
    }
    let ledger = Ledger::new((), Vec::new());
    let g = token_block_on(ledger.gauge(&api, TOKEN_NOW_MS)).unwrap();
    assert_eq!((g.live, g.soft_ceiling, g.hard_cap), (500, 300, 500));
    // The mint is blocked before POST.
    let err = token_lease(&ledger, &api, &token_keys("u1", &["A"]), TOKEN_NOW_MS)
        .unwrap_err()
        .to_string();
    assert!(err.contains(pigeon_core::tokens::CAPACITY_ERROR), "{err}");
    // A new run queues, with the reason; a gauge that is unknown does not hold it.
    let limits = Limits::default();
    let why = queue_reason(
        Executor,
        0,
        0,
        &limits,
        false,
        true,
        Some((g.live, g.soft_ceiling)),
    );
    assert_eq!(
        why.unwrap(),
        "queued: 500 live Cloudflare tokens, at or above the soft ceiling of 300 (waits until fewer than 300)"
    );
    assert_eq!(
        queue_reason(Executor, 0, 0, &limits, false, true, None),
        None
    );
    // Ten minutes on, the sweep deletes the expired 250 and stores what it kept.
    let later = TOKEN_NOW_MS + 600_000;
    let report = token_block_on(pigeon_core::tokens::sweep(&api, later)).unwrap();
    assert_eq!((report.deleted, report.kept_pigeon), (250, 250));
    ledger.gauge_set(report.kept_pigeon as u32, later).unwrap();
    let g = token_block_on(ledger.gauge(&api, later + 30_000)).unwrap();
    assert_eq!((g.live, g.account_total), (250, Some(250)));
    assert_eq!(
        queue_reason(
            Executor,
            0,
            0,
            &limits,
            false,
            true,
            Some((g.live, g.soft_ceiling))
        ),
        None
    );
}

#[test]
fn core_token_gauge_digest_entry_and_note() {
    use pigeon_capabilities::land::digest::tokens_entry;
    let below =
        tokens_entry(&json!({ "live": 10, "soft_ceiling": 300, "hard_cap": 500, "as_of": "t" }));
    assert_eq!(below["live"], 10);
    assert!(below.get("note").is_none());
    let at =
        tokens_entry(&json!({ "live": 300, "soft_ceiling": 300, "hard_cap": 500, "as_of": "t" }));
    assert!(
        at["note"]
            .as_str()
            .unwrap()
            .contains("at or above the soft ceiling of 300")
    );
}

/// Core's `approval` op for capability Workers: only kinds in the fixed table, the digest is
/// core's own, a Worker's wording is bounded, and an approval is read back only by the caller who
/// made it, as `expired` once it lapses.
#[test]
fn core_approval_op_for_capability_workers() {
    use pigeon_capabilities::split::{
        REMOTE_APPROVAL_KINDS, remote_digest, remote_kind, remote_plan, remote_view,
    };
    use pigeon_contract::{ApprovalRequest, CORE_OPS};
    use pigeon_core::approval::{self, Kind, State};

    assert!(CORE_OPS.contains(&"approval"));
    assert_eq!(REMOTE_APPROVAL_KINDS, ["cloud_change"]);
    assert!(!pigeon_capabilities::split::op_needs_bound("approval"));

    let ask = |v: Value| -> ApprovalRequest { serde_json::from_value(v).unwrap() };
    let create = ask(json!({
        "action": "create",
        "kind": "cloud_change",
        "subject": "cloud:scaleway:buckets:create",
        "payload": { "provider": "scaleway", "args": { "bucket": "b1" } },
        "lines": ["Create bucket `b1` in fr-par."],
    }));
    let planned = remote_plan(&create).unwrap();
    assert_eq!(planned.kind, Kind::Other("cloud_change".into()));
    assert_eq!(
        planned.summary,
        json!({ "plan": ["Create bucket `b1` in fr-par."] })
    );
    // The digest is core's own formula over the kind, subject and payload.
    let expected = approval::payload_digest(
        &Kind::Other("cloud_change".into()),
        "cloud:scaleway:buckets:create",
        &create.payload,
    );
    assert_eq!(planned.digest, expected);
    // `take` computes the same digest from the same plan, and another one from another plan.
    assert_eq!(remote_digest(&create).unwrap(), expected);
    let mut other = create.clone();
    other.payload["args"]["bucket"] = json!("b2");
    assert_ne!(remote_digest(&other).unwrap(), expected);

    // Kinds outside the table are refused, whatever the action: a Worker cannot make a tool call,
    // a draft, a plan of core's, or a kind nobody has heard of.
    for kind in [
        "tool_call",
        "instance_draft",
        "linked_plan",
        "observability_monitors",
        "",
    ] {
        let mut r = create.clone();
        r.kind = Some(kind.into());
        assert!(remote_kind(&r).is_err(), "{kind}");
        assert!(remote_plan(&r).is_err(), "{kind}");
        assert!(remote_digest(&r).is_err(), "{kind}");
    }
    let mut none = create.clone();
    none.kind = None;
    assert!(remote_plan(&none).is_err());

    // Bounded wording and payload.
    let broken = |edit: &dyn Fn(&mut ApprovalRequest)| {
        let mut r = create.clone();
        edit(&mut r);
        remote_plan(&r).is_err()
    };
    assert!(broken(&|r| r.subject = None));
    assert!(broken(&|r| r.subject = Some("two\nlines".into())));
    assert!(broken(&|r| r.subject = Some("x".repeat(121))));
    assert!(broken(&|r| r.lines.clear()));
    assert!(broken(&|r| r.lines = vec!["x".into(); 21]));
    assert!(broken(&|r| r.lines = vec!["  ".into()]));
    assert!(broken(&|r| r.lines = vec!["x".repeat(401)]));
    assert!(broken(&|r| r.payload = json!("a string")));
    assert!(broken(
        &|r| r.payload = json!({ "big": "x".repeat(17 * 1024) })
    ));

    // `get`: only the caller's own approval of a table kind, and a lapsed one reads expired.
    let record = |kind: Kind, caller: &str| {
        approval::new(
            "id1".into(),
            kind,
            planned.subject.clone(),
            planned.digest.clone(),
            planned.summary.clone(),
            create.payload.clone(),
            caller.into(),
            Some("person".into()),
            1_000,
        )
    };
    let mine = record(Kind::Other("cloud_change".into()), "u1");
    let view = remote_view(&mine, "u1", 2_000).unwrap();
    assert_eq!(view["state"], "pending");
    assert_eq!(view["kind"], "cloud_change");
    assert_eq!(view["payload"], create.payload);
    assert!(
        remote_view(&mine, "u2", 2_000).is_none(),
        "another caller's id says nothing"
    );
    assert!(
        remote_view(&record(Kind::ToolCall, "u1"), "u1", 2_000).is_none(),
        "a tool call's approval is not readable through this op"
    );
    let mut approved = mine.clone();
    approved.state = State::Approved;
    assert_eq!(
        remote_view(&approved, "u1", 2_000).unwrap()["state"],
        "approved"
    );
    let later = approved.expires_ms + 1;
    assert_eq!(
        remote_view(&approved, "u1", later).unwrap()["state"],
        "expired"
    );

    // The cloud gateway has its own caller key slot, as the other capability Workers do.
    assert_eq!(
        pigeon_capabilities::split::worker_key_name("cloud-gateway"),
        Some("CALLER_KEY_CLOUD_GATEWAY")
    );
}

/// Every tool core's smoke suite can build offline: the unit capabilities, the CI, models, cloud
/// and AI agents tools their Workers declare in their manifests.
fn core_served_tools() -> Vec<pigeon_core::mcp::Tool> {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::approvals::Approvals;
    use pigeon_capabilities::architecture::Architecture;
    use pigeon_capabilities::dispatch::Dispatch;
    use pigeon_capabilities::github::Github;
    use pigeon_capabilities::observability::Observability;
    use pigeon_capabilities::policy::Policy;
    use pigeon_capabilities::versioning::Versioning;
    use pigeon_contract::Service;
    use pigeon_core::mcp::Tool;

    let caps: Vec<Box<dyn Capability>> = vec![
        Box::new(Approvals),
        Box::new(Architecture),
        Box::new(Dispatch),
        Box::new(Github),
        Box::new(Observability {
            map: pigeon_core::lanes::Map {
                docs: vec![],
                shared: vec![],
                checks: vec![],
                core_first: None,
                workers: vec![],
            },
        }),
        Box::new(Versioning),
        Box::new(Policy {
            session_prefix: "claude/".into(),
            main: "main".into(),
        }),
    ];
    let mut tools: Vec<Tool> = caps.iter().flat_map(|c| c.tools()).collect();
    let ci = pigeon_ci::Ci {
        settings: pigeon_ci::pigeon::settings(pigeon_ci::Accounts::Parent("P".into())),
    };
    tools.extend(ci.tools());
    let models = pigeon_models::Models {
        gateways: Vec::new(),
        providers: Vec::new(),
        staged: Vec::new(),
        secrets_page: "https://x/secrets".into(),
        host: "h".into(),
        proxy_host: "p".into(),
    };
    // The Workers whose tools core merges from their manifests: leaked names keep `Tool`'s
    // static strings; a test process is short.
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    let manifests = [
        pigeon_ai_agents::service::Agents.manifest(),
        pigeon_cloud::CloudGateway::new().manifest(),
    ];
    let capabilities = manifests
        .into_iter()
        .flat_map(|m| m.capabilities)
        .chain([models.capability()]);
    for t in capabilities.flat_map(|cap| cap.tools) {
        tools.push(Tool {
            name: leak(&t.name),
            description: leak(&t.description),
            input_schema: t.input_schema,
        });
    }
    tools
}

/// The lint finds nothing in any tool core serves, and the conformance report counts them.
#[test]
fn core_every_served_tool_conforms_to_the_schema_rules() {
    let tools = core_served_tools();
    assert!(tools.len() > 40, "the tools were gathered");
    let report = pigeon_core::mcp::conformance(&tools);
    assert_eq!(report["violations"], json!([]), "no tool breaks a rule");
    assert_eq!(report["violation_count"], 0);
    assert_eq!(report["tools_checked"], tools.len());
    assert!(report["tools_list_bytes"].as_u64().unwrap() > 1000);
}

/// The lint catches an untyped property, an array with no items, a `$ref`, a bad name, an object
/// that declares nothing, and a top level that is not an object.
#[test]
fn core_schema_lint_catches_a_bad_schema() {
    use pigeon_core::mcp::lint_tool;
    let rules = |name: &str, schema: Value| -> Vec<(String, &'static str)> {
        lint_tool(name, &schema)
            .into_iter()
            .map(|v| (v.path, v.rule))
            .collect()
    };
    let good = json!({
        "type": "object",
        "properties": {
            "a": { "type": "string" },
            "b": { "anyOf": [{ "type": "boolean" }, { "type": "string" }] },
            "c": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
        }
    });
    assert!(rules("good-tool_1", good).is_empty());
    let bad = json!({
        "type": "object",
        "properties": {
            "untyped": { "description": "no type" },
            "list": { "type": "array" },
            "link": { "$ref": "#/defs/x" },
            "empty": { "type": "object" },
            "mixed": { "anyOf": [{ "type": "string" }, { "description": "no type" }] }
        }
    });
    let mut found = rules("bad name", bad);
    found.sort();
    assert_eq!(
        found,
        [
            ("".to_string(), "name"),
            ("/properties/empty".to_string(), "shape"),
            ("/properties/link".to_string(), "ref"),
            ("/properties/list".to_string(), "items"),
            ("/properties/mixed/anyOf/1".to_string(), "type"),
            ("/properties/untyped".to_string(), "type"),
        ]
    );
    // The top level must be an object, and may not be an anyOf.
    assert_eq!(
        rules("t", json!({ "type": "string" })),
        [("".into(), "top-type")]
    );
    let top_any = json!({ "anyOf": [{ "type": "object", "properties": {} }] });
    assert_eq!(rules("t", top_any), [("".to_string(), "top-type")]);
    assert_eq!(
        rules(
            &"x".repeat(65),
            json!({ "type": "object", "properties": {} })
        )
        .len(),
        1
    );
}

#[test]
fn core_artifacts_token_is_minted_once_and_a_401_mints_at_most_once_more() {
    use pigeon_core::artifacts::{TokenCache, with_cached_token};
    use std::cell::Cell;
    let cache = TokenCache::default();
    let mints = Cell::new(0u32);
    let expires = TOKEN_NOW_MS + 3_600_000;
    let mint = || async {
        mints.set(mints.get() + 1);
        Ok((format!("token-{}", mints.get()), expires))
    };
    let ok = |t: String| async move { Ok(t) };
    // Two requests share one token.
    let a = token_block_on(with_cached_token(&cache, "acc", TOKEN_NOW_MS, mint, ok)).unwrap();
    let b = token_block_on(with_cached_token(
        &cache,
        "acc",
        TOKEN_NOW_MS + 60_000,
        mint,
        ok,
    ))
    .unwrap();
    assert_eq!(
        (a.as_str(), b.as_str(), mints.get()),
        ("token-1", "token-1", 1)
    );
    // A 401 on the kept token drops it and mints once more.
    let uses = Cell::new(0u32);
    let refused_once = |t: String| {
        uses.set(uses.get() + 1);
        let first = uses.get() == 1;
        async move {
            if first {
                Err(worker::Error::RustError("/x: 401: refused".into()))
            } else {
                Ok(t)
            }
        }
    };
    let c = token_block_on(with_cached_token(
        &cache,
        "acc",
        TOKEN_NOW_MS,
        mint,
        refused_once,
    ))
    .unwrap();
    assert_eq!((c.as_str(), mints.get(), uses.get()), ("token-2", 2, 2));
    // A 401 that keeps coming mints once and stops.
    let always =
        |_: String| async { Err::<String, _>(worker::Error::RustError("/x: 401: no".into())) };
    assert!(token_block_on(with_cached_token(&cache, "acc", TOKEN_NOW_MS, mint, always)).is_err());
    assert_eq!(mints.get(), 3);
    // A token with under five minutes left is replaced.
    let d = token_block_on(with_cached_token(&cache, "acc", expires - 60_000, mint, ok)).unwrap();
    assert_eq!((d.as_str(), mints.get()), ("token-4", 4));
}

#[test]
fn scoped_mcp_discovery_marks_only_ci_reads() {
    use pigeon_core::mcp::{Server, Tool, answer};

    let server = Server {
        name: "fixture",
        version: "1",
        instructions: "",
    };
    let tools = [
        Tool::bare("ci_status", "Read a CI job"),
        Tool::bare("ci_jobs", "List CI jobs"),
        Tool::bare("call", "Dispatch a tool"),
    ];
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let mut reply = token_block_on(answer(&server, &tools, &request, async |_, _| {
        unreachable!("discovery must not execute a tool")
    }))
    .unwrap();
    pigeon_capabilities::ci::annotate_scoped_discovery(&mut reply);
    let wire: serde_json::Value =
        serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
    let tools = &wire["result"]["tools"];
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[1]["annotations"]["readOnlyHint"], true);
    assert!(tools[2].get("annotations").is_none());
}

#[test]
fn global_mcp_discovery_is_not_annotated_read_only() {
    use pigeon_capabilities::ci::annotate_discovery;
    use pigeon_core::mcp::{Server, Tool, answer};

    let server = Server {
        name: "fixture",
        version: "1",
        instructions: "",
    };
    let tools = [Tool::bare("ci_status", "Read a CI job")];
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let discover = || {
        token_block_on(answer(&server, &tools, &list, async |_, _| {
            unreachable!("discovery must not execute a tool")
        }))
        .unwrap()
    };
    let annotated = |reply: &Value| -> bool {
        let wire: Value = serde_json::from_slice(&serde_json::to_vec(reply).unwrap()).unwrap();
        wire["result"]["tools"][0]["annotations"]["readOnlyHint"] == true
    };

    // The global endpoint leaves discovery as the tools declare it.
    let mut global = discover();
    annotate_discovery(false, &list, &mut global);
    assert!(!annotated(&global));

    // A scoped endpoint marks the CI reads, but only when answering tools/list.
    let mut scoped = discover();
    annotate_discovery(true, &list, &mut scoped);
    assert!(annotated(&scoped));
    let mut other = discover();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call"});
    annotate_discovery(true, &call, &mut other);
    assert!(!annotated(&other));
}

#[test]
fn contextual_ci_callbacks_read_only_their_own_instance() {
    use pigeon_capabilities::ci::ScopeRequest;
    use pigeon_capabilities::split::verify_ci_scope;
    use pigeon_contract::{Refused, Signed, WorkerContext};

    let signed = |context: Option<WorkerContext>| Signed {
        caller: json!({"user": {"kind": "standard", "id": "owner"}}),
        iat: 0,
        exp: 1,
        nonce: String::new(),
        context,
    };
    let read = |instance: &str| ScopeRequest::Read {
        instance: instance.into(),
    };
    let attribute = ScopeRequest::Attribute {
        repo: "example/project".into(),
        job: "test".into(),
    };

    let bound = signed(Some(WorkerContext::new("pigeon-ci-gateway", Some("one"))));
    assert_eq!(verify_ci_scope(&bound, &read("one")), Ok(()));
    assert_eq!(
        verify_ci_scope(&bound, &read("two")),
        Err(Refused::InstanceMismatch)
    );
    assert_eq!(
        verify_ci_scope(&bound, &attribute),
        Err(Refused::InstanceMismatch)
    );
    // A context bound to no instance reads nothing and attributes nothing.
    let unbound = signed(Some(WorkerContext::new("pigeon-ci-gateway", None)));
    assert_eq!(
        verify_ci_scope(&unbound, &read("one")),
        Err(Refused::InstanceMismatch)
    );
    assert_eq!(
        verify_ci_scope(&unbound, &attribute),
        Err(Refused::InstanceMismatch)
    );
    // Legacy envelopes carry no context and keep their earlier behavior.
    let legacy = signed(None);
    assert_eq!(verify_ci_scope(&legacy, &read("two")), Ok(()));
    assert_eq!(verify_ci_scope(&legacy, &attribute), Ok(()));
}

/// The Secrets Store listing keeps reading pages while a page comes back full, so a store with
/// more than one page of secrets is listed whole.
#[test]
fn secrets_store_listing_reads_every_full_page() {
    use pigeon_core::secrets_store::{PER_PAGE, more_pages};
    assert!(more_pages(PER_PAGE));
    assert!(!more_pages(PER_PAGE - 1));
    assert!(!more_pages(0));
}

// ---- the architecture drawing (Direction A, the layered map) ----

/// The repository's files as core's build.rs embeds them: the map, each crate's Rust and each
/// Worker's wrangler.toml.
fn arch_repo_files() -> Vec<(String, String)> {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while !root.join("ci/workers.toml").exists() {
        assert!(root.pop(), "ci/workers.toml is above the checkout");
    }
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if p.is_dir() {
                walk(&p, root, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    let mut files = vec![(
        "ci/workers.toml".to_string(),
        std::fs::read_to_string(root.join("ci/workers.toml")).unwrap(),
    )];
    let mut crates: Vec<PathBuf> = std::fs::read_dir(root.join("src"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    crates.sort();
    for krate in crates {
        if let Ok(toml) = std::fs::read_to_string(krate.join("wrangler.toml")) {
            let rel = krate
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            files.push((format!("{rel}/wrangler.toml"), toml));
        }
        walk(&krate.join("src"), &root, &mut files);
    }
    files.sort();
    files
}

/// The JSON keys of `v`, as dotted paths, arrays' elements merged under `[]`.
fn arch_key_paths(v: &Value, at: &str, out: &mut std::collections::BTreeSet<String>) {
    match v {
        Value::Object(map) => {
            for (k, x) in map {
                let p = if at.is_empty() {
                    k.clone()
                } else {
                    format!("{at}.{k}")
                };
                out.insert(p.clone());
                arch_key_paths(x, &p, out);
            }
        }
        Value::Array(items) => {
            for x in items {
                arch_key_paths(x, &format!("{at}[]"), out);
            }
        }
        _ => {}
    }
}

/// `/architecture.json` keeps its shape: `commit`, `digest` and `model`, and the model's keys
/// exactly as before the drawing's fields were added, so the deploy and `site_publish`'s
/// pre-flight read it unchanged.
#[test]
fn core_architecture_public_json_keys_are_pinned() {
    use pigeon_capabilities::architecture::{Source, describe, public};
    use pigeon_capabilities::site::architecture_json;
    use std::collections::BTreeSet;
    let files = arch_repo_files();
    let paths: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let sources: Vec<Source> = files
        .iter()
        .map(|(path, text)| Source { path, text })
        .collect();
    let caps = arch_home_capabilities();
    let hosted = pigeon_capabilities::Hosted {
        worker: "pigeon-platform",
        capabilities: &caps,
        sources: &paths,
    };
    let model = serde_json::to_value(public(&describe(&sources, &hosted))).unwrap();
    let page: Value = serde_json::from_str(&architecture_json(&model, "d1").unwrap()).unwrap();
    let mut keys = BTreeSet::new();
    arch_key_paths(&page, "", &mut keys);
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    assert_eq!(keys, ARCH_PUBLIC_KEYS);
}

/// The keys of `/architecture.json` for home's model, before the drawing's fields were added.
const ARCH_PUBLIC_KEYS: &[&str] = &[
    "commit",
    "digest",
    "model",
    "model.commit",
    "model.digest",
    "model.externals",
    "model.externals[].by",
    "model.externals[].detail",
    "model.externals[].kind",
    "model.externals[].name",
    "model.files",
    "model.hostnames",
    "model.hostnames[].access",
    "model.hostnames[].by",
    "model.hostnames[].host",
    "model.hostnames[].public_paths",
    "model.hostnames[].worker",
    "model.links",
    "model.links[].from",
    "model.links[].kind",
    "model.links[].to",
    "model.links[].via",
    "model.parts",
    "model.parts[].bindings",
    "model.parts[].calls",
    "model.parts[].capability",
    "model.parts[].interface",
    "model.parts[].name",
    "model.parts[].permissions",
    "model.parts[].summary",
    "model.resources",
    "model.resources.containers",
    "model.resources.gateways",
    "model.resources.mirrors",
    "model.resources.objects",
    "model.resources.permissions",
    "model.resources.queues",
    "model.resources.repos",
    "model.resources.secrets",
    "model.resources.unused",
    "model.resources.zone",
    "model.versions",
    "model.versions[].kind",
    "model.versions[].name",
    "model.versions[].version",
    "model.versions[].worker",
    "model.workers",
    "model.workers[].after",
    "model.workers[].containers",
    "model.workers[].crons",
    "model.workers[].deploy_job",
    "model.workers[].handlers",
    "model.workers[].lane",
    "model.workers[].merged_into",
    "model.workers[].name",
    "model.workers[].objects",
    "model.workers[].objects[].binding",
    "model.workers[].objects[].class",
    "model.workers[].objects[].owner",
    "model.workers[].published_by",
    "model.workers[].queues",
    "model.workers[].queues[].queue",
    "model.workers[].queues[].role",
    "model.workers[].routes",
    "model.workers[].secrets",
    "model.workers[].services",
    "model.workers[].services[].binding",
    "model.workers[].services[].service",
    "model.workers[].source",
    "model.workers[].tools",
    "model.workers[].uses",
    "model.workers[].workers_dev",
];

/// Home's capabilities as core hosts them (src/platform/src/settings.rs), with the capability
/// Workers' from their own manifests, so the model is the one the deployed Worker describes.
fn arch_home_capabilities() -> Vec<Box<dyn pigeon_capabilities::Capability>> {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::remote::{Binding, Remote};
    use pigeon_capabilities::*;
    use pigeon_contract::Service;
    let zone = "pigeon.dev";
    let host = "platform.pigeon.dev";
    let proxy_host = "proxy.pigeon.dev";
    let map = pigeon_core::lanes::parse(&arch_repo_files()[0].1).unwrap();
    let pk = || passkeys::Passkeys {
        host: host.into(),
        site_name: "pigeon".into(),
    };
    let remote = |binding: &'static str, worker: &'static str, m: pigeon_contract::Manifest| {
        m.capabilities
            .into_iter()
            .map(move |c| {
                Box::new(Remote::new(&Binding { binding, worker }, c)) as Box<dyn Capability>
            })
            .collect::<Vec<_>>()
    };
    let mut caps: Vec<Box<dyn Capability>> = vec![
        Box::new(public_host::PublicHost {
            zone: zone.into(),
            host: host.into(),
            worker: "pigeon-platform".into(),
            also: Vec::new(),
            tool: "setup_platform",
        }),
        Box::new(public_host::PublicHost {
            zone: zone.into(),
            host: proxy_host.into(),
            worker: "pigeon-proxy".into(),
            also: vec!["pigeon-platform".into()],
            tool: "setup_proxy_host",
        }),
        Box::new(site::Site {
            zone: zone.into(),
            worker: "pigeon-platform".into(),
            release: Some(site::HOME_SITE.into()),
        }),
        Box::new(source::Source {
            namespace: "pigeon".into(),
            repo: "pigeon".into(),
            default_branch: "main".into(),
            description: "pigeon".into(),
            import_from: None,
            queue: "pigeon-source-events".into(),
            proxy_remote: None,
        }),
        Box::new(mirror::Mirror {
            source: mirror::Source {
                namespace: "pigeon".into(),
                repo: "pigeon".into(),
                branches: vec!["main".into()],
            },
            url: "https://github.com/pigeon-security/pigeon.git".into(),
            token_binding: "GITHUB_MIRROR_TOKEN".into(),
            tool: "source_mirror",
            history: Some(pigeon_capabilities::history_rewrite::Settings {
                branch: "main".into(),
                bucket: "pigeon-history-rewrite".into(),
            }),
        }),
        Box::new(apple::Apple),
        Box::new(data_read::DataRead {
            accounts: Vec::new(),
        }),
        Box::new(users::Users { host: host.into() }),
        Box::new(pk()),
        Box::new(oauth::OAuth {
            host: host.into(),
            passkeys: pk(),
        }),
        Box::new(secrets::Secrets {
            host: host.into(),
            parent: "CF_PARENT_TOKEN".into(),
        }),
        Box::new(proxy::Tokens {
            proxy_host: proxy_host.into(),
            backup: Some(proxy::Backup {
                git: pigeon_proxies::git_proxy::GitProxy {
                    host: proxy_host.into(),
                    namespace: "pigeon".into(),
                    repo: "pigeon".into(),
                    protected: "refs/heads/main".into(),
                    prefix: "refs/heads/claude/".into(),
                },
                cf: pigeon_proxies::cf_proxy::CfProxy {
                    host: proxy_host.into(),
                    script: "pigeon-platform".into(),
                    others: Vec::new(),
                    queues: Vec::new(),
                    containers: Vec::new(),
                    land_repo: "pigeon/pigeon".into(),
                    artifacts: Vec::new(),
                },
            }),
        }),
        Box::new(approvals::Approvals),
        Box::new(policy::Policy {
            session_prefix: "claude/".into(),
            main: "main".into(),
        }),
        Box::new(land::Land {
            settings: land::Settings {
                namespace: "pigeon".into(),
                repo: "pigeon".into(),
                main: "refs/heads/main".into(),
                parent: "CF_PARENT_TOKEN".into(),
                test_job: "test".into(),
                deploy_job: "deploy".into(),
                deploy_connector: Some("containers".into()),
                portal_servers: vec!["pigeon".into()],
                portal_host: format!("mcp.{zone}"),
                setup_connectors: true,
                map: map.clone(),
            },
        }),
        Box::new(observability::Observability { map }),
        Box::new(dispatch::Dispatch),
        Box::new(split::Split { bindings: &[] }),
        Box::new(github::Github),
        Box::new(architecture::Architecture),
        Box::new(versioning::Versioning),
        Box::new(linked::Linked { host: host.into() }),
        Box::new(ingest::Ingest {
            targets: Vec::new(),
            accounts: Vec::new(),
            passkeys: pk(),
        }),
        Box::new(pigeon_capabilities::email::Email),
        Box::new(instances::Instances {
            zone: zone.into(),
            passkeys: pk(),
        }),
        Box::new(instances::MultiInstance),
        Box::new(site_passkeys::SitePasskeys { zone: zone.into() }),
        Box::new(console::Console {
            host: host.into(),
            passkeys: pk(),
        }),
        Box::new(changelog::Changelog {
            namespace: "pigeon".into(),
            repo: "pigeon".into(),
            branch: "main".into(),
            bucket: "pigeon-changelog".into(),
        }),
    ];
    let models = pigeon_models::Models {
        gateways: vec![pigeon_models::Gateway {
            id: "pigeon".into(),
            kind: pigeon_core::ai_gateway::GatewayKind::Credits,
        }],
        providers: Vec::new(),
        staged: Vec::new(),
        secrets_page: "https://x/secrets".into(),
        host: host.into(),
        proxy_host: proxy_host.into(),
    };
    let models_manifest = pigeon_contract::Manifest {
        capabilities: vec![models.capability()],
        ..pigeon_cloud::CloudGateway::new().manifest()
    };
    let sites: pigeon_contract::CapabilityManifest = serde_json::from_value(json!({
        "name": "sites",
        "tools": [{ "name": "site_render", "description": "A tool.", "inputSchema": { "type": "object" } }]
    }))
    .unwrap();
    caps.extend(remote("MODELS", "pigeon-model-gateway", models_manifest));
    caps.extend(remote(
        "CI",
        "pigeon-ci-gateway",
        pigeon_ci::CiGateway::new(
            pigeon_ci::pigeon::settings(pigeon_ci::Accounts::Scoped),
            b"key".to_vec(),
        )
        .manifest(),
    ));
    caps.push(Box::new(Remote::new(
        &Binding {
            binding: "SITES",
            worker: "pigeon-sites",
        },
        sites,
    )));
    caps.extend(remote(
        "AI_AGENTS",
        "pigeon-ai-agents",
        pigeon_ai_agents::service::Agents.manifest(),
    ));
    caps.push(Box::new(pigeon_capabilities::cloud_scope::Inline));
    caps.push(Box::new(pigeon_capabilities::digitalocean::DigitalOcean));
    caps
}

/// Home's model, as the deployed core describes it.
fn arch_home_model() -> pigeon_capabilities::architecture::Model {
    use pigeon_capabilities::architecture::{Source, describe};
    let files = arch_repo_files();
    let paths: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let sources: Vec<Source> = files
        .iter()
        .map(|(path, text)| Source { path, text })
        .collect();
    let caps = arch_home_capabilities();
    let hosted = pigeon_capabilities::Hosted {
        worker: "pigeon-platform",
        capabilities: &caps,
        sources: &paths,
    };
    describe(&sources, &hosted)
}

/// A linked instance's own model: one Worker, three hostnames, a bucket and two capabilities.
fn arch_linked_model() -> pigeon_capabilities::architecture::Model {
    use pigeon_capabilities::architecture::instance_model;
    use pigeon_capabilities::instances::{record::Instance, tools::Scope};
    let record: Instance = serde_json::from_value(json!({
        "id": "docs", "title": "Docs",
        "account": { "kind": "linked", "account_id": "0123456789abcdef0123456789abcdef" },
        "zones": ["example.org"], "worker": "example",
        "sites": [{ "name": "docs", "bucket": "example-site", "targets": [
            { "kind": "zone", "hostname": "www.example.org", "route": "www.example.org/*", "enabled": true },
            { "kind": "domain", "hostname": "docs.example.org" },
            { "kind": "subdomain", "label": "example" }
        ] }],
        "source": { "state": "enabled" },
        "observability": { "state": "enabled" }
    }))
    .unwrap();
    let scope = Scope::new(&record).unwrap();
    let platform = json!({
        "commit": "0123456789ab", "digest": "d1",
        "resources": { "zone": "pigeon.example" },
        "parts": [{ "name": "source", "summary": "Read-only source." }]
    });
    let tools = vec![
        "source_read_file".to_string(),
        "observability_worker_metrics".into(),
    ];
    instance_model(&record, scope.capabilities(), &tools, &platform)
}

/// Two Workers bound to each other, one hostname, and no services at all.
fn arch_bare_model() -> pigeon_capabilities::architecture::Model {
    use pigeon_capabilities::architecture::{Hostname, Link, Model, Worker};
    let worker = |name: &str, tools: &[&str]| Worker {
        name: name.into(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        handlers: vec!["fetch".into()],
        ..Worker::default()
    };
    let link = |from: &str, to: &str, via: &str| Link {
        from: from.into(),
        to: to.into(),
        via: via.into(),
        kind: "service binding".into(),
    };
    Model {
        workers: vec![worker("front", &[]), worker("back", &[])],
        hostnames: vec![Hostname {
            host: "app.example.net".into(),
            worker: "front".into(),
            by: "site".into(),
            access: Vec::new(),
            behind_access: false,
            public_paths: Vec::new(),
            redirect: None,
        }],
        links: vec![
            link("front", "back", "BACK"),
            link("back", "front", "FRONT"),
        ],
        ..Model::default()
    }
}

/// No two cards of a layout overlap, and each lies inside the canvas.
fn arch_assert_tidy(l: &pigeon_capabilities::architecture::Layout, what: &str) {
    for (i, a) in l.cards.iter().enumerate() {
        assert!(
            a.x >= 0.0 && a.y >= 0.0 && a.x + a.w <= l.w + 0.5 && a.y + a.h <= l.h + 0.5,
            "{what}: {} lies inside {}x{}: {:?}",
            a.id,
            l.w,
            l.h,
            (a.x, a.y, a.w, a.h)
        );
        for b in &l.cards[i + 1..] {
            let apart =
                a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y;
            assert!(apart, "{what}: {} and {} overlap", a.id, b.id);
        }
    }
}

/// The drawing is laid out from the instance it draws: home's many Workers, gateways and
/// services; a linked instance's one Worker with its bucket; two Workers and no services. A
/// row, bus or layer with nothing in it is not drawn, in either width.
#[test]
fn core_architecture_layout_fits_the_instance() {
    use pigeon_capabilities::architecture::{Mode, Width, layout};
    let rows = |l: &pigeon_capabilities::architecture::Layout| -> Vec<&str> {
        l.rows.iter().map(|r| r.id).collect()
    };
    let kinds = |l: &pigeon_capabilities::architecture::Layout| -> Vec<&str> {
        let mut k: Vec<&str> = l.edges.iter().map(|e| e.kind).collect();
        k.sort_unstable();
        k.dedup();
        k
    };

    // Home: every row, the bus from the hub, the services where their callers are.
    let home = arch_home_model();
    let full = layout(&home, Mode::Full, Width::Wide);
    arch_assert_tidy(&full, "home full");
    assert_eq!(full.hub.as_deref(), Some("pigeon-platform"));
    for row in [
        "hostnames",
        "edge",
        "bindings",
        "inner",
        "services",
        "outside",
        "called",
    ] {
        assert!(
            rows(&full).contains(&row),
            "home has {row}: {:?}",
            rows(&full)
        );
    }
    for kind in [
        "host", "link", "bus", "binding", "object", "service", "through", "dispatch", "tool", "arc",
    ] {
        assert!(
            kinds(&full).contains(&kind),
            "home draws {kind}: {:?}",
            kinds(&full)
        );
    }
    let card = |l: &pigeon_capabilities::architecture::Layout, id: &str| {
        l.cards
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("{id} is drawn"))
            .clone()
    };
    // AI Gateway and the portal are in the account; Buildkite MCP hangs from the portal;
    // Containers is no service, but a pill on ci-gateway.
    assert_eq!(card(&full, "service:AI Gateway").row, "services");
    assert_eq!(card(&full, "service:MCP Server Portal").row, "services");
    assert_eq!(card(&full, "service:Buildkite MCP").row, "outside");
    assert!(full.edges.iter().any(|e| e.kind == "through"
        && e.from == "service:MCP Server Portal"
        && e.to == "service:Buildkite MCP"));
    assert!(!full.cards.iter().any(|c| c.name == "Cloudflare Containers"));
    assert!(full.marks.iter().any(|m| m.text == "⧉ CiRunner on core"));
    // AI Gateway hangs under the model gateway, not core.
    let gw = card(&full, "worker:pigeon-model-gateway");
    let ai = card(&full, "service:AI Gateway");
    assert!(
        ai.x >= gw.x && ai.x < gw.x + gw.w,
        "AI Gateway is under the model gateway"
    );
    // Each binding drop is labelled with both sides.
    assert!(full.edges.iter().any(|e| e.kind == "binding"
        && e.to == "worker:pigeon-model-gateway"
        && e.label.as_deref() == Some("MODELS ⇄ PLATFORM")));
    // Tool calls: ai-agents → model-gateway beneath the cards.
    assert!(full.edges.iter().any(|e| {
        e.kind == "arc"
            && e.from == "worker:pigeon-ai-agents"
            && e.to == "worker:pigeon-model-gateway"
            && e.label
                .as_deref()
                .is_some_and(|l| l.starts_with("models_* · "))
    }));
    // Route counts on the platform host; /mcp is tagged there.
    assert!(full.marks.iter().any(|m| m.text == "/mcp · every tool"));
    // Declared beside each route, a trailing comment or the first line of its arm: the GitHub
    // App's and CI's webhooks both count on the platform host.
    for chip in ["webhook 2", "sign-in 9", "redirect 9", "token 2"] {
        assert!(full.marks.iter().any(|m| m.text == chip), "{chip}");
    }
    // The services' hosts never show twice; the drawing names no host it does not have.
    let compact = layout(&home, Mode::Compact, Width::Wide);
    arch_assert_tidy(&compact, "home compact");
    assert!(compact.edges.iter().all(|e| e.layer == "base"));
    assert!(
        compact
            .marks
            .iter()
            .all(|m| m.layer == "base" && m.kind != "pill")
    );
    for narrow in [Mode::Full, Mode::Compact] {
        let n = layout(&home, narrow, Width::Narrow);
        assert_eq!(n.w, 360.0);
        arch_assert_tidy(&n, "home narrow");
    }

    // A linked instance: one Worker under its three hostnames, its bucket in the account; no
    // bus, no outside rows, no tool calls.
    let linked = arch_linked_model();
    for (mode, width) in [
        (Mode::Full, Width::Wide),
        (Mode::Compact, Width::Wide),
        (Mode::Full, Width::Narrow),
    ] {
        let l = layout(&linked, mode, width);
        arch_assert_tidy(&l, "linked");
        assert_eq!(l.hub.as_deref(), Some("example"));
        assert_eq!(
            rows(&l),
            ["hostnames", "edge", "services"],
            "{mode:?} {width:?}"
        );
        assert_eq!(l.cards.iter().filter(|c| c.kind == "worker").count(), 1);
        assert_eq!(
            card(&l, "service:example-site").place.as_deref(),
            Some("account")
        );
        for none in [
            "bus", "binding", "object", "dispatch", "tool", "arc", "through",
        ] {
            assert!(!kinds(&l).contains(&none), "linked draws no {none}");
        }
        assert!(!l.marks.iter().any(|m| m.text.contains("SERVICE BINDINGS")
            || m.text.contains("OUTSIDE")
            || m.text.contains("CALLED BY")));
        if width == Width::Wide {
            // The Worker spans its hostnames' columns.
            let w = card(&l, "worker:example");
            let hosts: Vec<_> = l.cards.iter().filter(|c| c.kind == "hostname").collect();
            assert_eq!(hosts.len(), 3);
            assert!((w.x - hosts[0].x).abs() < 0.5);
            assert!((w.x + w.w - hosts[2].x - hosts[2].w).abs() < 0.5);
        }
    }

    // Two Workers and no services: the bus, and nothing below the account.
    let bare = arch_bare_model();
    for width in [Width::Wide, Width::Narrow] {
        let l = layout(&bare, Mode::Full, width);
        arch_assert_tidy(&l, "bare");
        assert!(
            !rows(&l)
                .iter()
                .any(|r| ["services", "outside", "called"].contains(r))
        );
        assert!(kinds(&l).contains(&"binding"));
        assert!(
            !kinds(&l)
                .iter()
                .any(|k| ["dispatch", "tool", "arc"].contains(k))
        );
        assert!(
            l.marks.iter().all(|m| m.layer == "base"),
            "no tools, no tool layer"
        );
    }
    let l = layout(&bare, Mode::Full, Width::Wide);
    assert!(
        l.edges
            .iter()
            .any(|e| e.label.as_deref() == Some("BACK ⇄ FRONT"))
    );
}

/// Every drawing has its own marker and pattern ids, so two on one page keep their
/// arrowheads; compact draws no tool layer and no route counts; each has a title.
#[test]
fn core_architecture_drawings_are_their_own() {
    use pigeon_capabilities::architecture::{Mode, Theme, Width, draw};
    let ids = |svg: &str| -> std::collections::BTreeSet<String> {
        svg.match_indices("id=\"")
            .map(|(i, _)| {
                let rest = &svg[i + 4..];
                rest[..rest.find('"').unwrap()].to_string()
            })
            .collect()
    };
    let home = arch_home_model();
    let linked = arch_linked_model();
    let drawings = [
        draw(&home, Mode::Full, Width::Wide, Theme::Auto),
        draw(&home, Mode::Compact, Width::Wide, Theme::Auto),
        draw(&home, Mode::Compact, Width::Narrow, Theme::Auto),
        draw(&home, Mode::Full, Width::Wide, Theme::Dark),
        draw(&linked, Mode::Full, Width::Wide, Theme::Auto),
    ];
    for (i, a) in drawings.iter().enumerate() {
        assert!(a.svg.starts_with("<svg "));
        assert!(a.svg.contains("<title id=") && a.svg.contains("aria-labelledby="));
        assert!(!a.svg.contains("<script"));
        let mine = ids(&a.svg);
        assert!(mine.len() >= 4, "{mine:?}");
        for r in a.svg.match_indices("url(#") {
            let rest = &a.svg[r.0 + 5..];
            let id = &rest[..rest.find(')').unwrap()];
            assert!(mine.contains(id), "{id} is defined in its own drawing");
        }
        for b in &drawings[i + 1..] {
            assert!(mine.is_disjoint(&ids(&b.svg)), "ids are per drawing");
        }
    }
    let compact = &drawings[1].svg;
    assert!(!compact.contains("class=\"tools\"") && !compact.contains("tl-b\" x"));
    assert!(!compact.contains("routes by check") && !compact.contains("pl-open-b\" x"));
    assert!(drawings[0].svg.contains("class=\"tools\""));
    assert!(drawings[0].svg.contains("routes by check"));
    assert!(drawings[0].text.contains("pigeon-platform (hub)"));
    // Dark draws the dark tokens only; auto carries both.
    assert!(drawings[3].svg.contains("--bg:#141418") && !drawings[3].svg.contains("--bg:#FFFFFF"));
    assert!(drawings[0].svg.contains("prefers-color-scheme:dark"));

    // pigeon.dev/architecture: the compact drawing of the public view, wide and for a phone,
    // as images in a <picture>, and no script anywhere.
    let shown = pigeon_capabilities::architecture::public_drawable(&home);
    let wide = draw(&shown, Mode::Compact, Width::Wide, Theme::Auto).svg;
    let narrow = draw(&shown, Mode::Compact, Width::Narrow, Theme::Auto).svg;
    let build = pigeon_core::home::Build {
        commit: "0123456789ab",
        digest: "d1",
    };
    let page = pigeon_core::home::architecture_picture(&wide, Some(&narrow), build);
    assert!(page.contains(
        "<picture><source media=\"(max-width: 640px)\" srcset=\"data:image/svg+xml;base64,"
    ));
    assert!(!page.contains("<svg") && !page.contains("<script"));
    assert!(pigeon_core::site_publish::scriptless(
        "text/html; charset=utf-8",
        page.as_bytes()
    ));
    for svg in [&wide, &narrow] {
        assert!(pigeon_core::site_publish::scriptless(
            "image/svg+xml",
            svg.as_bytes()
        ));
    }
}

/// What the drawing depends on is declared on the real model: every service has a place and
/// a capability, every `through` names a service, every Worker is reached, every tool call
/// reaches a Worker hosting the tool, and every route declares its check. A model that lacks
/// them is told so.
#[test]
fn core_architecture_check_is_clean_on_the_real_model() {
    use pigeon_capabilities::architecture::{Dependency, Worker, check};
    let home = arch_home_model();
    let findings = check(&home);
    assert!(findings.is_empty(), "{findings:#?}");
    assert!(!home.tool_calls.is_empty() && !home.route_kinds.is_empty());
    let mut broken = arch_bare_model();
    broken.externals.push(Dependency {
        name: "Thing".into(),
        kind: "API".into(),
        through: "Nowhere".into(),
        ..Dependency::default()
    });
    broken.workers.push(Worker {
        name: "lonely".into(),
        ..Worker::default()
    });
    let rules: Vec<&str> = check(&broken).iter().map(|f| f.rule).collect();
    for rule in [
        "external_place",
        "external_by",
        "external_through",
        "worker_unreached",
    ] {
        assert!(rules.contains(&rule), "{rule}: {rules:?}");
    }
}

/// Every Cloudflare API call is counted by method, path template and status class: ids, names
/// and query strings never reach a template, and a rate-limit refusal is its own class.
#[test]
fn core_cloudflare_calls_counted_by_template_and_class() {
    use pigeon_core::api_calls::{class, codes, drain, due, record, restore, template};
    for (path, want) in [
        (
            "/accounts/00000000000000000000000000000003/tokens/0123abcd",
            "/accounts/{id}/tokens/{id}",
        ),
        (
            "/accounts/acc/tokens?page=2&per_page=50",
            "/accounts/{id}/tokens",
        ),
        (
            "/accounts/acc/tokens/permission_groups",
            "/accounts/{id}/tokens/permission_groups",
        ),
        (
            "/accounts/acc/tokens/verify",
            "/accounts/{id}/tokens/verify",
        ),
        (
            "/accounts/acc/artifacts/namespaces/pigeon/repos/blog/tokens/t1",
            "/accounts/{id}/artifacts/namespaces/{id}/repos/{id}/tokens/{id}",
        ),
        (
            "/accounts/acc/workers/observability/telemetry/query",
            "/accounts/{id}/workers/observability/telemetry/query",
        ),
        (
            "/accounts/acc/workers/services/pigeon-platform",
            "/accounts/{id}/workers/services/{id}",
        ),
        ("/zones?name=pigeon.dev", "/zones"),
        (
            "/zones/023e105f4ecef8ad9ca31a8372d0c353/dns_records",
            "/zones/{id}/dns_records",
        ),
        (
            "/accounts/acc/r2/buckets/site/objects/img/a.png",
            "/accounts/{id}/r2/buckets/{id}/objects/{id}",
        ),
        (
            "/accounts/acc/billable-usage",
            "/accounts/{id}/billable-usage",
        ),
        ("/graphql", "/graphql"),
    ] {
        assert_eq!(template(path), want, "{path}");
    }
    // An unknown segment holding anything but lowercase words is an id all the same.
    assert_eq!(
        template("/accounts/a/widgets/Secret.Name@x"),
        "/accounts/{id}/widgets/{id}"
    );

    assert_eq!(class(Some(200), &[]), "2xx");
    assert_eq!(class(Some(404), &[7003]), "4xx");
    assert_eq!(class(Some(429), &[]), "429");
    assert_eq!(class(Some(400), &[10429]), "429");
    assert_eq!(class(Some(503), &[]), "5xx");
    assert_eq!(class(None, &[]), "error");
    let refused =
        json!({ "success": false, "errors": [{ "code": 10429, "message": "slow down" }] });
    assert_eq!(codes(&refused), vec![10429]);

    // Counted per method, template and class; drained once; put back when the store fails.
    record("GET", "/accounts/a/tokens?page=1", Some(200), &[]);
    record("GET", "/accounts/a/tokens?page=2", Some(200), &[]);
    record("GET", "/accounts/a/workers/services/w", Some(400), &[10429]);
    record("DELETE", "/accounts/a/tokens/t9", Some(404), &[]);
    assert!(due(120_000.0));
    let counted = drain(120_000.0);
    let seen: Vec<(&str, &str, &str, u64)> = counted
        .iter()
        .map(|c| (c.method.as_str(), c.path.as_str(), c.class.as_str(), c.n))
        .collect();
    assert_eq!(
        seen,
        vec![
            ("GET", "/accounts/{id}/tokens", "2xx", 2),
            ("DELETE", "/accounts/{id}/tokens/{id}", "4xx", 1),
            ("GET", "/accounts/{id}/workers/services/{id}", "429", 1),
        ]
    );
    assert!(drain(120_001.0).is_empty());
    restore(counted.clone());
    // Flushed less than a minute ago: not due yet, though counts wait.
    assert!(!due(150_000.0));
    assert!(due(180_001.0));
    assert_eq!(drain(180_001.0), counted);
    // No template carries the account, a token id or a query value.
    let text = serde_json::to_string(&counted).unwrap();
    for leak in ["t9", "page", "?", "/a/"] {
        assert!(!text.contains(leak), "{leak} in {text}");
    }
}

/// `session`'s repository lookup is kept for five minutes per repository, and forgotten when the
/// lookup finds nothing, when the work after it fails, or when it is asked to be.
#[test]
fn core_artifacts_repo_lookup_is_kept_and_forgotten() {
    use pigeon_core::artifacts::{REPO_KEPT_MS, Repo, RepoCache, with_cached_repo};
    use std::cell::Cell;
    let cache = RepoCache::default();
    let lookups = Cell::new(0u32);
    let found = || async {
        lookups.set(lookups.get() + 1);
        Ok(Some(Repo {
            namespace: "pigeon".into(),
            name: "blog".into(),
            remote: format!("https://artifacts.example/blog-{}", lookups.get()),
            default_branch: Some("main".into()),
        }))
    };
    let mint = |r: Repo| async move { Ok(format!("token for {}", r.remote)) };
    let key = RepoCache::key("acc", "pigeon", "blog");
    let run = |now: i64| token_block_on(with_cached_repo(&cache, &key, now, found, mint));

    // Two sessions within five minutes look the repository up once.
    let (a, ta) = run(TOKEN_NOW_MS).unwrap();
    let (b, _) = run(TOKEN_NOW_MS + 60_000).unwrap();
    assert_eq!(
        (a.remote.as_str(), b.remote.as_str(), lookups.get()),
        (
            "https://artifacts.example/blog-1",
            "https://artifacts.example/blog-1",
            1
        )
    );
    assert_eq!(ta, "token for https://artifacts.example/blog-1");
    // Five minutes on, it is looked up again.
    let (c, _) = run(TOKEN_NOW_MS + REPO_KEPT_MS).unwrap();
    assert_eq!(
        (c.remote.as_str(), lookups.get()),
        ("https://artifacts.example/blog-2", 2)
    );

    // The work failing (a 404 on the git token's mint) forgets it.
    let gone =
        |_: Repo| async { Err::<String, _>(worker::Error::RustError("/x: 404: no repo".into())) };
    let now = TOKEN_NOW_MS + REPO_KEPT_MS + 1;
    assert!(token_block_on(with_cached_repo(&cache, &key, now, found, gone)).is_err());
    assert_eq!(
        lookups.get(),
        2,
        "the kept repository served the failed try"
    );
    assert!(cache.get(&key, now).is_none());
    run(now).unwrap();
    assert_eq!(lookups.get(), 3);

    // Asked to forget (the git proxy's upstream 404), it is looked up again.
    cache.forget(&key);
    run(now).unwrap();
    assert_eq!(lookups.get(), 4);

    // A repository that does not exist, or a lookup that fails, is not kept.
    let other = RepoCache::key("acc", "pigeon", "missing");
    let none = || async { Ok(None) };
    let err = token_block_on(with_cached_repo(&cache, &other, now, none, mint)).unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    assert!(cache.get(&other, now).is_none());
    let failing = || async { Err(worker::Error::RustError("/x: 500: down".into())) };
    assert!(token_block_on(with_cached_repo(&cache, &other, now, failing, mint)).is_err());
    assert!(cache.get(&other, now).is_none());
    // Other repositories keep their own entries.
    assert!(cache.get(&key, now).is_some());
}

#[test]
fn data_backup_versions_and_governance() {
    use pigeon_ingest::datastore::{
        backup_governance, backup_object_key, backup_retention, sha256_hex,
    };

    let sha = sha256_hex(b"portable manifest");
    let changed = sha256_hex(b"portable manifest\n");
    let key = "runs/東京/checkpoint.json";
    let version = backup_object_key(key, &sha);
    assert_eq!(version, backup_object_key(key, &sha));
    assert_ne!(version, backup_object_key(key, &changed));
    assert_ne!(
        version,
        backup_object_key("elsewhere/checkpoint.json", &sha)
    );
    assert!(version.starts_with("backup/v1/"));
    assert!(version.ends_with(&sha));
    assert!(!version.contains(key));

    let config = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention><Mode>GOVERNANCE</Mode><Days>30</Days></DefaultRetention></Rule></ObjectLockConfiguration>";
    assert!(backup_governance(config));
    assert!(!backup_governance(&config.replace("30", "0")));
    assert!(!backup_governance(
        &config.replace("GOVERNANCE", "COMPLIANCE")
    ));
    assert!(!backup_governance(
        "<ObjectLockEnabled>Enabled</ObjectLockEnabled>"
    ));
    let retention = "<Retention><Mode>GOVERNANCE</Mode><RetainUntilDate>2027-01-01T00:00:00Z</RetainUntilDate></Retention>";
    assert_eq!(backup_retention(retention), Some("2027-01-01T00:00:00Z"));
    assert_eq!(
        backup_retention(&retention.replace("GOVERNANCE", "OFF")),
        None
    );
}

#[test]
fn data_backup_refuses_public_bucket_and_delete_capability() {
    use pigeon_ingest::datastore::{backup_is_private, backup_key_scope};

    let private = "<AccessControlPolicy><Owner><ID>account</ID></Owner><AccessControlList><Grant><Grantee><ID>account</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>";
    assert!(backup_is_private(private));
    assert!(!backup_is_private(&private.replace(
        "</AccessControlList>",
        "<Grant><Permission>READ</Permission></Grant></AccessControlList>"
    )));
    let scoped = serde_json::json!({
        "buckets": [{"id": "bucket_id", "name": "pigeon-backup"}],
        "capabilities": ["listBuckets", "listFiles", "readBuckets", "readFiles", "writeFiles",
                         "readBucketRetentions", "readFileRetentions"],
        "namePrefix": "backup/v1/"
    });
    assert!(backup_key_scope(&scoped, "pigeon-backup"));
    assert!(!backup_key_scope(&scoped, "source-bucket"));
    let mut unsafe_key = scoped;
    unsafe_key["capabilities"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!("deleteFiles"));
    assert!(!backup_key_scope(&unsafe_key, "pigeon-backup"));
}

#[test]
fn data_backup_inventory_checkpoints_one_bounded_page() {
    use pigeon_ingest::backup_inventory::{Message, PAGE_SIZE, next};
    let entries = vec![("blobs/object".into(), "first-etag".into()); PAGE_SIZE as usize];
    let page = next(
        "stream",
        Some("checkpoint"),
        entries,
        Some("following".into()),
    )
    .unwrap();
    assert_eq!(page.len(), PAGE_SIZE as usize + 1);
    assert!(matches!(&page[0], Message::Copy { generation, key, etag }
        if generation == "stream" && key == "blobs/object" && etag == "first-etag"));
    assert!(
        matches!(page.last(), Some(Message::Inventory { cursor: Some(cursor), .. })
        if cursor == "following")
    );
    assert!(
        next(
            "stream",
            Some("following"),
            vec![],
            Some("following".into())
        )
        .is_none()
    );
    assert!(
        next("stream", Some("following"), vec![], None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn data_backup_resumes_exact_sha256_and_owns_each_checkpoint() {
    use pigeon_ingest::backup_digest::BackupDigest;
    use pigeon_ingest::backup_inventory::{CLAIM_PROGRESS, INSERT_PROGRESS, SAVE_PROGRESS};
    use pigeon_ingest::datastore;

    for len in [0, 1, 55, 56, 63, 64, 65, 127, 128, 129, 4096, 65531] {
        let bytes = (0..len)
            .map(|i| ((i * 13 + 7) % 256) as u8)
            .collect::<Vec<_>>();
        let checkpoint = len / 128 * 64;
        let mut state = BackupDigest::default();
        state.update(&bytes[..checkpoint]).unwrap();
        assert_eq!(state.bytes(), checkpoint as u64);
        let encoded = serde_json::to_string(&state).unwrap();
        let restored: BackupDigest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            restored.finish(&bytes[checkpoint..]).unwrap(),
            datastore::sha256_hex(&bytes),
        );
    }
    assert!(BackupDigest::default().update(b"unaligned").is_none());

    let db = rusqlite::Connection::open_in_memory().unwrap();
    let migration = datastore::MIGRATIONS
        .iter()
        .find(|m| m.id == "0004_backup_progress")
        .unwrap();
    db.execute_batch(migration.sql).unwrap();
    assert_eq!(db.execute(INSERT_PROGRESS, ["copy", "initial"]).unwrap(), 1);
    assert_eq!(
        db.execute(INSERT_PROGRESS, ["copy", "duplicate"]).unwrap(),
        0
    );
    let claim = |owner, expires, now| {
        db.execute(
            CLAIM_PROGRESS,
            rusqlite::params![owner, expires, "copy", now],
        )
        .unwrap()
    };
    let save = |owner, checkpoint, release| {
        db.execute(
            SAVE_PROGRESS,
            rusqlite::params![checkpoint, "copy", owner, release],
        )
        .unwrap()
    };
    assert_eq!(claim("delivery-one", 100, 1), 1);
    assert_eq!(claim("competing", 150, 2), 0);
    assert_eq!(claim("delivery-one", 100, 3), 1);
    assert_eq!(save("delivery-one", "one part", 1), 1);
    assert_eq!(claim("delivery-two", 150, 4), 1);
    assert_eq!(save("delivery-one", "stale", 1), 0);
    assert_eq!(claim("after-expiry", 300, 151), 1);
    assert_eq!(save("after-expiry", "succeeded", 0), 1);
    assert_eq!(claim("before-audit", 301, 152), 0);
    assert_eq!(save("after-expiry", "audited", 1), 1);
    assert_eq!(claim("after-audit", 302, 153), 1);
    assert_eq!(
        db.query_row(
            "SELECT body FROM backup_progress WHERE id = 'copy'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "audited"
    );
}

#[test]
fn immutable_multipart_requires_verified_bytes_and_reconciles_only_its_write() {
    use pigeon_ingest::datastore::sha256_hex;
    use pigeon_ingest::immutable_multipart::{
        CREATE_ONLY, Checkpoint, PART_BYTES, PartAction, Reconciliation, Write, reconcile,
    };

    let first = vec![42; PART_BYTES as usize];
    let last = [33, 44];
    let mut all = first.clone();
    all.extend(last);
    let digest = sha256_hex(&all);
    let id = "b".repeat(64);
    let key = pigeon_ingest::blob_key(&digest);
    let size = all.len() as u64;
    let mut checkpoint = Checkpoint::new(Write::new(&key, size, id.clone()).unwrap());
    let etag = "a".repeat(32);
    assert!(checkpoint.completion_xml().is_none());
    assert_eq!(checkpoint.pin(2, &last), None);
    assert_eq!(checkpoint.pin(1, &first), Some(PartAction::Upload));

    let raw = serde_json::to_string(&checkpoint).unwrap();
    let mut checkpoint: Checkpoint = serde_json::from_str(&raw).unwrap();
    let mut changed = first.clone();
    changed[0] = 1;
    assert_eq!(checkpoint.pin(1, &changed), None);
    assert_eq!(checkpoint.confirm(1, &first, "<illegal>"), None);
    assert_eq!(checkpoint.confirm(1, &first, &etag), Some(()));
    assert_eq!(checkpoint.pin(1, &first), Some(PartAction::Replay));
    assert_eq!(checkpoint.pin(2, &[33, 45]), None);
    assert!(checkpoint.completion_xml().is_none());
    assert_eq!(checkpoint.confirm(2, &last, &etag), Some(()));
    assert!(
        checkpoint
            .completion_xml()
            .unwrap()
            .contains("<PartNumber>2</PartNumber>")
    );
    assert_eq!(CREATE_ONLY, ("if-none-match", "*"));
    assert_eq!(
        reconcile(&checkpoint.write, Some((size, Some(&digest), Some(&id)))),
        Reconciliation::Ours
    );
    assert_eq!(
        reconcile(&checkpoint.write, Some((size, Some(&digest), Some(&etag)))),
        Reconciliation::AlreadyPresent
    );
    assert_eq!(
        reconcile(&checkpoint.write, None),
        Reconciliation::Unresolved
    );
}

/// A checkpoint with parts pinned ahead of the verified prefix reads back inside an internally
/// tagged enum, as the Data Worker saves it (`Saved`, tagged by `state`): the part-number keys
/// of `ahead` are JSON strings, which serde refuses for integer keys behind such a tag.
#[test]
fn immutable_multipart_checkpoint_with_parts_ahead_reads_back_behind_a_state_tag() {
    use pigeon_ingest::datastore::sha256_hex;
    use pigeon_ingest::immutable_multipart::{Checkpoint, PART_BYTES, PartAction, Write};

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    enum Saved {
        Open { id: String, checkpoint: Checkpoint },
    }

    let first = vec![7; PART_BYTES as usize];
    let last = [1, 2, 3];
    let mut all = first.clone();
    all.extend(last);
    let digest = sha256_hex(&all);
    let key = pigeon_ingest::blob_key(&digest);
    let mut checkpoint =
        Checkpoint::new(Write::new(&key, all.len() as u64, "c".repeat(64)).unwrap());
    // Pinned, not yet confirmed: the part waits in `ahead`.
    assert_eq!(checkpoint.pin(1, &first), Some(PartAction::Upload));
    let saved = Saved::Open {
        id: "upload".into(),
        checkpoint,
    };
    let raw = serde_json::to_string(&saved).unwrap();
    assert!(raw.contains(r#""ahead":{"1":"#), "{raw}");
    let Saved::Open { mut checkpoint, .. } = serde_json::from_str(&raw).unwrap();
    // The pin survived the round trip: the same bytes replay to an upload, others are refused.
    assert_eq!(checkpoint.pin(1, &first), Some(PartAction::Upload));
    let mut changed = first.clone();
    changed[0] = 0;
    assert_eq!(checkpoint.pin(1, &changed), None);
    assert_eq!(checkpoint.confirm(1, &first, &"a".repeat(32)), Some(()));
    assert_eq!(checkpoint.confirm(2, &last, &"b".repeat(32)), Some(()));
    assert!(checkpoint.completion_xml().is_some());
}

/// The Data Worker signs the create-only completion with its bucket-scoped parent key directly
/// (no session token), and maps R2's answers to a definitive close, a refusal or a retry.
#[test]
fn immutable_multipart_completion_is_signed_by_the_parent_key_and_maps_r2_answers() {
    use pigeon_core::s3;
    use pigeon_ingest::immutable_multipart::{Completion, completion_headers};

    let account = "0".repeat(32);
    let endpoint = s3::Endpoint {
        base: format!("https://{account}.r2.cloudflarestorage.com"),
        region: "auto".into(),
    };
    let keys = s3::parse_keys("parentkeyid:parentsecret").unwrap();
    let key = pigeon_ingest::blob_key(&"c".repeat(64));
    let xml = "<CompleteMultipartUpload></CompleteMultipartUpload>";
    let signed = s3::sign(
        "POST",
        &endpoint,
        &s3::object_path("person-a-data", &key),
        &[("uploadId".into(), "upload-1".into())],
        &completion_headers(),
        &pigeon_ingest::datastore::sha256_hex(xml.as_bytes()),
        &keys,
        "20261128T000000Z",
    );
    let header = |name: &str| {
        signed
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(header("if-none-match"), Some("*"));
    assert_eq!(header("content-type"), Some("application/xml"));
    assert_eq!(header("x-amz-security-token"), None);
    let authorization = header("authorization").unwrap();
    assert!(
        authorization
            .starts_with("AWS4-HMAC-SHA256 Credential=parentkeyid/20261128/auto/s3/aws4_request,")
    );
    assert!(authorization.contains(
        "SignedHeaders=content-type;host;if-none-match;x-amz-content-sha256;x-amz-date,"
    ));

    let error = |code: &str| {
        format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>m</Message></Error>")
    };
    let ok = "<CompleteMultipartUploadResult><ETag>\"x-3\"</ETag></CompleteMultipartUploadResult>";
    assert_eq!(Completion::of(200, ok), Completion::Completed);
    let gone = Completion::of(404, &error("NoSuchUpload"));
    assert!(gone.definitive() && !gone.refused());
    let exists = Completion::of(412, &error("PreconditionFailed"));
    assert_eq!(exists, Completion::PreconditionFailed);
    assert!(exists.definitive());
    // A 404 without NoSuchUpload (say, NoSuchBucket) does not close the upload.
    let bucket = Completion::of(404, &error("NoSuchBucket"));
    assert!(!bucket.definitive() && bucket.refused());
    assert_eq!(bucket.detail(), "404 NoSuchBucket");
    let denied = Completion::of(403, &error("AccessDenied"));
    assert!(denied.refused() && !denied.definitive());
    assert_eq!(denied.detail(), "403 AccessDenied");
    // An error inside a 200 is not a completion; a 5xx, a conflict or a throttle is retried.
    let inside = Completion::of(200, &error("InternalError"));
    assert!(!inside.refused() && !inside.definitive());
    assert_eq!(inside.detail(), "200 InternalError");
    for status in [409, 429, 500, 503] {
        let answer = Completion::of(status, &error("SlowDown"));
        assert!(!answer.refused() && !answer.definitive());
    }
    // The detail is bounded to the code; anything else in the body never reaches it.
    assert_eq!(
        Completion::of(400, "<Error><Code>Bad code!</Code></Error>").detail(),
        "400"
    );
    assert_eq!(Completion::of(502, "").detail(), "502");
}

#[test]
fn managed_source_signing_batches_overlap_without_duplicate_keys() {
    use pigeon_ingest_runner::source_signing::{PARALLEL, Signed, SigningQueue};
    use std::{
        collections::BTreeSet,
        sync::{
            Barrier, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    // Compare a single signing slot with the production limit using fixed RPC latency.
    // Distinct contiguous runs correspond to the next keys in a provider listing.
    fn run(limit: usize) -> (usize, u128) {
        let queue = SigningQueue::new(limit);
        let objects: Vec<String> = (0..1024).map(|n| format!("key-{n:04}")).collect();
        queue.listed(objects.iter().map(String::as_str));
        let requested: Vec<&str> = (0..1024).step_by(64).map(|i| objects[i].as_str()).collect();
        let begin = Barrier::new(requested.len());
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let signed = Mutex::new(BTreeSet::new());
        let started = Instant::now();
        thread::scope(|threads| {
            for key in requested {
                let begin = &begin;
                let active = &active;
                let peak = &peak;
                let signed = &signed;
                let queue = &queue;
                threads.spawn(move || {
                    begin.wait();
                    let url = queue
                        .url(key, |keys, batch| {
                            assert!(batch);
                            assert_eq!(keys.len(), 64);
                            peak.fetch_max(
                                active.fetch_add(1, Ordering::SeqCst) + 1,
                                Ordering::SeqCst,
                            );
                            for key in keys {
                                assert!(
                                    signed.lock().unwrap().insert(key.clone()),
                                    "duplicate signing {key}"
                                );
                            }
                            thread::sleep(Duration::from_millis(20));
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok(Signed::Urls(
                                keys.iter()
                                    .map(|key| {
                                        format!("https://example.com/{key}?X-Amz-Expires=60")
                                    })
                                    .collect(),
                            ))
                        })
                        .expect("a URL for the requested key");
                    assert!(url.contains(key));
                });
            }
        });
        assert_eq!(signed.lock().unwrap().len(), 1024);
        let metrics = queue.stages().managed_source();
        assert_eq!(metrics.signing_rpc.count, 16);
        assert_eq!(metrics.url_acquire.count, 16);
        assert!(metrics.signer_wait.count > 0);
        (peak.load(Ordering::SeqCst), started.elapsed().as_millis())
    }

    let (serial, serial_ms) = run(1);
    let (parallel, parallel_ms) = run(PARALLEL);
    assert_eq!(serial, 1);
    assert!((2..=PARALLEL).contains(&parallel));
    eprintln!(
        "local simulated signer, 16 × 64 keys, 20 ms/RPC: serial {serial_ms} ms, bounded {parallel_ms} ms (peak {parallel})"
    );
}

#[test]
fn managed_source_signing_coalesces_and_checks_short_urls() {
    use pigeon_ingest_runner::source_signing::{PARALLEL, Signed, SigningQueue};
    use std::{
        sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };

    let queue = SigningQueue::new(PARALLEL);
    let begin = Barrier::new(12);
    let calls = AtomicUsize::new(0);
    thread::scope(|threads| {
        for _ in 0..12 {
            threads.spawn(|| {
                begin.wait();
                let url = queue
                    .url("same", |keys, batch| {
                        assert!(batch);
                        assert_eq!(keys, ["same"]);
                        calls.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        Ok(Signed::Urls(vec![
                            "https://example.com/same?X-Amz-Expires=60".into(),
                        ]))
                    })
                    .unwrap();
                assert!(url.contains("/same"));
            });
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(queue.stages().managed_source().url_cache_hits, 11);

    // Older signing workers refuse batches. Later misses go straight to their single-key RPC.
    assert!(
        queue
            .url("compat", |_, batch| Ok(if batch {
                Signed::Unsupported
            } else {
                Signed::Urls(vec!["https://example.com/compat?X-Amz-Expires=60".into()])
            }))
            .is_ok()
    );

    let short = queue.url("short", |_, batch| {
        assert!(!batch);
        thread::sleep(Duration::from_millis(1100));
        Ok(Signed::Urls(vec![
            "https://example.com/short?X-Amz-Expires=3".into(),
        ]))
    });
    assert!(
        short.is_err(),
        "the RPC already consumed the usable lifetime"
    );
    assert!(
        queue
            .url("short", |_, batch| {
                assert!(!batch);
                Ok(Signed::Urls(vec![
                    "https://example.com/short?X-Amz-Expires=60".into(),
                ]))
            })
            .is_ok(),
        "an exhausted URL must not be cached"
    );

    use pigeon_ingest::source_credentials::{REQUEST_MAX, Read};
    let escaped = SigningQueue::new(PARALLEL);
    let keys: Vec<String> = (0..64)
        .map(|n| format!("key-{n:02}-{}", "\\".repeat(400)))
        .collect();
    escaped.listed(keys.iter().map(String::as_str));
    escaped
        .url(&keys[0], |keys, batch| {
            assert!(batch);
            let body = serde_json::to_vec(&Read::GetMany {
                keys: keys.to_vec(),
            })
            .unwrap();
            assert!(body.len() <= REQUEST_MAX);
            assert!(
                keys.len() < 64,
                "escaped keys need fewer than 64 signatures per RPC"
            );
            Ok(Signed::Urls(
                keys.iter()
                    .map(|key| format!("https://example.com/{key}?X-Amz-Expires=60"))
                    .collect(),
            ))
        })
        .unwrap();

    use pigeon_ingest::timing::{Stage, Stages};
    let stages = Stages::new();
    stages.add(Stage::SourceOpen, 2_000_000, 0);
    stages.add(Stage::SourceOpen, 4_999_999, 0);
    let stat = stages.snapshot(1, 1, 10_000);
    assert_eq!(stat.source_open.p50_ms, Some(5000.0));
    assert_eq!(stat.source_open.p95_ms, Some(5000.0));
}
