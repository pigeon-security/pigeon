//! Sites and blogs: the apex, rendering, auth and deploys.

use super::*;

/// The apex (pigeon.dev) answers only the site's pages; the platform's paths never answer there.
#[test]
fn site_on_the_apex() {
    use pigeon_capabilities::Capability;
    use pigeon_capabilities::site::{PAGES, Site, is_apex, page};
    use pigeon_core::home::{Asset, Route};

    assert!(is_apex("pigeon.dev", "pigeon.dev"), "the apex");
    assert!(is_apex("PIGEON.dev", "pigeon.dev"), "ignoring case");
    for host in [
        "platform.pigeon.dev",
        "proxy.pigeon.dev",
        "www.pigeon.dev",
        "pigeon.dev.evil.com",
    ] {
        assert!(!is_apex(host, "pigeon.dev"), "{host} is not the apex");
    }

    // The same pages and images pigeon-sites serves, so the apex looks the same on either.
    assert_eq!(PAGES, ["/", "/architecture", "/architecture.json"]);
    let want = [Route::Home, Route::Architecture, Route::Json];
    for (path, want) in PAGES.iter().zip(want) {
        assert_eq!(page("GET", path), Some(want), "GET {path}");
        assert_eq!(page("HEAD", path), Some(want), "HEAD {path}");
    }
    for a in Asset::ALL {
        assert_eq!(
            page("GET", a.path()),
            Some(Route::Asset(a)),
            "GET {}",
            a.path()
        );
    }
    assert_eq!(
        page("GET", "/logo.png"),
        None,
        "the iOS app icon is pigeon-sites' alone"
    );
    for path in [
        "/mcp",
        "/auth/",
        "/oauth/token",
        "/.well-known/oauth-authorization-server",
        "/secrets",
        "/tokens",
        "/health",
        "/git/x",
        "/cf/client/v4",
        "/settings",
        "/architecture.json/",
        "//",
    ] {
        assert_eq!(page("GET", path), None, "GET {path} on the apex");
    }
    for (method, path) in [
        ("POST", "/"),
        ("PUT", "/architecture.json"),
        ("DELETE", "/"),
        ("POST", "/favicon-32.png"),
    ] {
        assert_eq!(page(method, path), None, "{method} {path} on the apex");
    }

    let site = Site {
        zone: "pigeon.dev".into(),
        worker: "pigeon-platform".into(),
        release: Some(pigeon_capabilities::site::HOME_SITE.into()),
    };
    let fp = site.footprint();
    assert_eq!(fp.hostnames.len(), 1, "one hostname");
    let h = &fp.hostnames[0];
    assert_eq!(h.host, "pigeon.dev", "the apex");
    assert_eq!(h.worker, "pigeon-platform", "served by the platform");
    assert!(h.access.is_empty(), "in public");
    assert!(fp.workers.is_empty(), "no Worker of its own");
    let tools: Vec<String> = site.tools().iter().map(|t| t.name.to_string()).collect();
    assert_eq!(tools, ["site_publish"], "site_publish only");
    let schema = &site.tools()[0].input_schema;
    assert_eq!(
        schema["properties"],
        json!({}),
        "since S1 the apex is core's alone: no Worker to choose"
    );
}

/// A bucket in the suite: every object by key.
#[derive(Default)]
struct MemBucket(std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>);

impl pigeon_core::site_publish::Store for MemBucket {
    async fn list(&self, prefix: &str) -> worker::Result<Vec<String>> {
        Ok(self
            .0
            .borrow()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
    async fn get(&self, key: &str) -> worker::Result<Option<Vec<u8>>> {
        Ok(self.0.borrow().get(key).cloned())
    }
    async fn put(&self, key: &str, _ctype: &str, body: Vec<u8>) -> worker::Result<()> {
        self.0.borrow_mut().insert(key.to_string(), body);
        Ok(())
    }
    async fn put_objects(&self, objects: Vec<pigeon_core::r2::ObjectWrite>) -> worker::Result<()> {
        for o in objects {
            self.0.borrow_mut().insert(o.key, o.body);
        }
        Ok(())
    }
}

/// Area: sites. S1: core serves the home instance's published landing release on the apex. The
/// console redirect and the built-in architecture pages and images answer first, whatever the
/// release holds; every other GET is the release's file (or its 404 page), with the apex's
/// script-free CSP, read from the bucket the way a linked instance's site Worker reads its own;
/// with no release, or nothing to answer `/`, the built-in home page answers. A file carrying
/// script is never served.
#[test]
fn apex_serves_the_home_release() {
    use super::core::token_block_on as run;
    use pigeon_capabilities::site::{
        Apex, FromRelease, apex, architecture_json, from_release, headers,
    };
    use pigeon_core::home::{self, Asset, Route};
    use pigeon_core::site_publish::{self, live, scriptless};

    // The order of routes: the console redirect, then the built-in dynamic routes, then the
    // release; anything but GET or HEAD is 404.
    assert_eq!(
        apex("GET", "/platform/inbox", Some("q=1")),
        Apex::Console("https://platform.pigeon.dev/app/inbox?q=1".into())
    );
    assert_eq!(
        apex("GET", "/architecture", None),
        Apex::Built(Route::Architecture)
    );
    assert_eq!(
        apex("HEAD", "/architecture.json", None),
        Apex::Built(Route::Json)
    );
    for a in Asset::ALL {
        assert_eq!(
            apex("GET", a.path(), None),
            Apex::Built(Route::Asset(a)),
            "{}",
            a.path()
        );
    }
    for path in [
        "/",
        "/about",
        "/about/",
        "/assets/pigeon.css",
        "/404.html",
        "/logo.png",
        "/x",
    ] {
        assert_eq!(apex("GET", path, None), Apex::Release, "{path}");
        assert_eq!(apex("HEAD", path, None), Apex::Release, "{path}");
    }
    for (method, path) in [
        ("POST", "/"),
        ("PUT", "/about"),
        ("DELETE", "/architecture.json"),
    ] {
        assert_eq!(apex(method, path, None), Apex::NotFound, "{method} {path}");
    }

    // The home landing, rendered by landing@1 with a page, and published as the home deploy
    // stages it: blobs, manifest, provenance, then `live`.
    let mut input = landing_site();
    input.pages = vec![(
        "about.md".into(),
        "+++\ntitle = \"About\"\n+++\n\nAbout pigeon.\n".into(),
    )];
    let out = pigeon_landing::render(&input).expect("the landing renders");
    let mut files: Vec<(String, Vec<u8>, String)> = out
        .files
        .iter()
        .map(|(p, (b, t))| (p.clone(), b.clone(), t.to_string()))
        .collect();
    // A release that also holds the dynamic routes' paths: the built-in ones still win.
    for p in ["architecture.json", "architecture", "platform/index.html"] {
        files.push((
            p.into(),
            b"from the release".to_vec(),
            "text/plain; charset=utf-8".into(),
        ));
    }
    let bucket = MemBucket::default();
    assert_eq!(
        run(live(&bucket, None)).unwrap(),
        None,
        "nothing is live yet"
    );
    let commit = "c".repeat(40);
    let provenance = json!({
        "instance": "pigeon-security/platform", "site": "landing", "base_url": "https://pigeon.dev",
        "commit": commit, "template": "landing@1",
    });
    let staged = run(site_publish::stage(
        &bucket,
        &provenance,
        files,
        &mut |_| {},
    ))
    .unwrap();
    assert_eq!(
        run(live(&bucket, None)).unwrap(),
        None,
        "staged is not live"
    );
    run(site_publish::activate(&bucket, &staged.release, None)).unwrap();
    let l = run(live(&bucket, None)).unwrap().expect("a live release");
    assert_eq!(l.release, staged.release);
    assert_eq!(l.commit.as_deref(), Some(commit.as_str()));
    assert_eq!(
        run(live(&bucket, Some(&l))).unwrap().as_ref(),
        Some(&l),
        "kept as read"
    );
    for path in [
        "/architecture.json",
        "/architecture",
        "/platform",
        "/platform/",
    ] {
        assert_ne!(
            apex("GET", path, None),
            Apex::Release,
            "{path} is never the release's"
        );
    }

    let blob = |b: &str| bucket.0.borrow()[&pigeon_core::r2::blob_key(b)].clone();
    let header =
        |h: &[(&str, String)], k: &str| h.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
    let served = |path: &str| match from_release(&l, path, None, "pigeon-platform") {
        FromRelease::File {
            status,
            blob: b,
            content_type,
            headers,
        } => (status, blob(b), content_type.to_string(), headers),
        other => panic!("{path}: {other:?}"),
    };
    // `/` and the pages: the release's files, with its CSP and caching.
    let (status, body, kind, h) = served("/");
    assert_eq!((status, kind.as_str()), (200, "text/html; charset=utf-8"));
    let index = String::from_utf8(body.clone()).unwrap();
    assert!(index.contains("<h1>Find the pattern. Act with confidence.</h1>"));
    assert!(scriptless(&kind, &body));
    assert_eq!(
        header(&h, "Content-Security-Policy").as_deref(),
        Some(home::CSP)
    );
    assert_eq!(
        header(&h, "X-Content-Type-Options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(
        header(&h, "Cache-Control").as_deref(),
        Some("public, max-age=60")
    );
    assert_eq!(header(&h, "X-Pigeon-Release"), Some(l.release.clone()));
    assert_eq!(header(&h, "X-Pigeon-Commit"), Some(commit.clone()));
    assert_eq!(
        header(&h, "X-Served-By").as_deref(),
        Some("pigeon-platform")
    );
    let etag = header(&h, "ETag").unwrap();
    for path in ["/about", "/about/", "/about/index.html", "/%61bout"] {
        let (status, body, _, _) = served(path);
        assert_eq!(status, 200, "{path}");
        assert!(
            String::from_utf8(body).unwrap().contains("About pigeon."),
            "{path}"
        );
    }
    let (status, css, kind, h) = served("/assets/pigeon.css");
    assert_eq!((status, kind.as_str()), (200, "text/css; charset=utf-8"));
    assert_eq!(css, pigeon_landing::CSS.as_bytes());
    assert_eq!(
        header(&h, "Cache-Control").as_deref(),
        Some("public, max-age=3600")
    );
    // The stylesheet is the apex's own, so the CSP allows it, and still no script.
    assert!(home::CSP.contains("style-src 'self'"));
    assert!(index.contains("<link rel=\"stylesheet\" href=\"/assets/pigeon.css\">"));
    // A path the release lacks: its 404 page, with 404; a `..` never resolves.
    for path in [
        "/nope",
        "/about/nope",
        "/%2e%2e/etc/passwd",
        "/assets/../index.html",
    ] {
        let (status, body, kind, h) = served(path);
        assert_eq!(status, 404, "{path}");
        assert!(
            String::from_utf8(body.clone())
                .unwrap()
                .contains("Page not found"),
            "{path}"
        );
        assert!(scriptless(&kind, &body));
        assert_eq!(
            header(&h, "Content-Security-Policy").as_deref(),
            Some(home::CSP)
        );
    }
    // A client holding the file: 304, with the same headers.
    match from_release(&l, "/", Some(&etag), "pigeon-platform") {
        FromRelease::NotModified { headers } => assert_eq!(header(&headers, "ETag"), Some(etag)),
        other => panic!("{other:?}"),
    }
    // A malformed escape: the built-in answer.
    assert_eq!(from_release(&l, "/%zz", None, "w"), FromRelease::Fallback);

    // `/architecture.json` is built in and names the deployed commit, first and at the top
    // level, as deploy.sh and site_publish's pre-flight read it.
    let model = json!({ "commit": "a".repeat(40), "workers": [] });
    let page = architecture_json(&model, "49fdb709").unwrap();
    let parsed: Value = serde_json::from_str(&page).unwrap();
    assert_eq!(parsed["commit"], json!("a".repeat(40)));
    assert_eq!(parsed["model"], model);
    let first = page.find("\"commit\"").unwrap();
    assert!(page[first..].starts_with(&format!("\"commit\": \"{}\"", "a".repeat(40))));

    // No release, or none that answers `/`: the built-in home page, never a 5xx.
    for (named, keep_manifest) in [("not-a-release", true), (staged.release.as_str(), false)] {
        let b = MemBucket::default();
        for (k, v) in bucket.0.borrow().iter() {
            if keep_manifest || !k.starts_with("deploys/") {
                b.0.borrow_mut().insert(k.clone(), v.clone());
            }
        }
        b.0.borrow_mut()
            .insert("live".into(), named.as_bytes().to_vec());
        assert_eq!(run(live(&b, None)).unwrap(), None, "{named}");
    }
    let mut no_index = l.clone();
    no_index.manifest.remove("/index.html");
    assert_eq!(
        from_release(&no_index, "/", None, "w"),
        FromRelease::Fallback
    );
    assert!(matches!(
        from_release(&no_index, "/about", None, "w"),
        FromRelease::File { status: 200, .. }
    ));
    let mut bare = no_index.clone();
    bare.manifest.remove("/404.html");
    assert_eq!(
        from_release(&bare, "/nope", None, "w"),
        FromRelease::Fallback
    );
    let fallback = home::home_html(None);
    assert!(scriptless("text/html; charset=utf-8", fallback.as_bytes()));
    assert_eq!(
        header(
            &headers("text/html; charset=utf-8", None, "w"),
            "Content-Security-Policy"
        )
        .as_deref(),
        Some(home::CSP)
    );

    // No script is ever served: a script file is not answered at all, and a page, stylesheet or
    // drawing carrying one is refused when read.
    let mut scripted = l.clone();
    let entry = |kind: &str| pigeon_core::r2::Entry {
        blob: "0".repeat(64),
        content_type: kind.into(),
        size: 1,
    };
    scripted
        .manifest
        .insert("/app.js".into(), entry("text/javascript; charset=utf-8"));
    scripted
        .manifest
        .insert("/app.wasm".into(), entry("application/wasm"));
    assert_eq!(
        from_release(&scripted, "/app.js", None, "w"),
        FromRelease::Fallback
    );
    assert_eq!(
        from_release(&scripted, "/app.wasm", None, "w"),
        FromRelease::Fallback
    );
    let html = "text/html; charset=utf-8";
    for bad in [
        "<p>x</p><SCRIPT>alert(1)</SCRIPT>",
        "<a href=\"JavaScript:alert(1)\">x</a>",
        "<img src=x onerror=alert(1)>",
        "<body onload = \"x()\">",
        "<svg/onload=x>",
        "<a href=x\"onclick=y>",
    ] {
        assert!(!scriptless(html, bad.as_bytes()), "{bad}");
    }
    assert!(!scriptless(
        "image/svg+xml; charset=utf-8",
        b"<svg><script>x</script></svg>"
    ));
    assert!(!scriptless(
        "text/css; charset=utf-8",
        b"a { background: url(javascript:x) }"
    ));
    for fine in [
        "<p>Turn it on = off.</p>",
        "<a href=\"/one\">once</a>",
        "<p data-on=\"x\">",
    ] {
        assert!(scriptless(html, fine.as_bytes()), "{fine}");
    }
    assert!(
        scriptless("image/png", b"\x89PNG<script>"),
        "images are not markup"
    );
    for (_, body, kind, _) in ["/", "/about", "/nope", "/assets/pigeon.css"].map(served) {
        assert!(scriptless(&kind, &body));
    }
}

/// Area: sites. S1 leaves linked instances' site Worker as it was: it reads the same bucket
/// layout core now reads for the apex (`live`, `deploys/`, `release-meta/`, `blobs/`, the 404
/// page) with the same resolution and caching, and core's apex code is not in it.
#[test]
fn linked_site_worker_serving_unchanged() {
    use pigeon_core::r2::{Entry, LIVE, blob_key, manifest_key};
    use pigeon_core::site_publish::{NOT_FOUND_PAGE, cache_control, release_key, resolve};

    let js = include_str!("../../src/capabilities/src/instances/site_worker.js");
    for line in [
        "const RECHECK_MS = 30_000;",
        "return serveSite(request, env.SITE, path);",
        "const siteStates = new WeakMap();",
        &format!("const live = await bucket.get(\"{LIVE}\");"),
        "if (!release.startsWith(\"release-\")) return",
        "const m = await bucket.get(`deploys/${release}.json`);",
        "const meta = await bucket.get(`release-meta/${release}.json`);",
        "if (path.split(\"/\").includes(\"..\")) return null;",
        "const candidate = `${path.replace(/\\/+$/, \"\")}/index.html`;",
        &format!(
            "key = Object.hasOwn(s.manifest, \"{NOT_FOUND_PAGE}\") ? \"{NOT_FOUND_PAGE}\" : null;"
        ),
        "const etag = `\"${entry.blob}\"`;",
        &format!("? \"{}\"", cache_control("/index.html")),
        &format!(": \"{}\",", cache_control("/a.png")),
        "const obj = await bucket.get(`blobs/${entry.blob}`);",
        "if (!s.manifest) return plain(503, \"Nothing is deployed here yet.\");",
    ] {
        assert!(js.contains(line), "site_worker.js: {line}");
    }
    assert!(!js.contains("HOME_SITE") && !js.contains("Content-Security-Policy"));
    assert_eq!(manifest_key("release-x"), "deploys/release-x.json");
    assert_eq!(release_key("release-x"), "release-meta/release-x.json");
    assert_eq!(blob_key("ab"), "blobs/ab");
    assert_eq!(cache_control("/feed.xml"), "public, max-age=60");
    // The same resolution as the JS: exact, then `index.html`, never `..`.
    let e = || Entry {
        blob: "b".into(),
        content_type: "text/html".into(),
        size: 1,
    };
    let m: pigeon_core::r2::Manifest = ["/index.html", "/a/index.html", "/b.html"]
        .map(|k| (k.to_string(), e()))
        .into();
    for (path, want) in [
        ("/", Some("/index.html")),
        ("/a", Some("/a/index.html")),
        ("/a/", Some("/a/index.html")),
        ("/a//", Some("/a/index.html")),
        ("/b.html", Some("/b.html")),
        ("/b", None),
        ("/a/../index.html", None),
        ("/c", None),
    ] {
        assert_eq!(resolve(&m, path), want, "{path}");
    }
}

/// The blog renderer (`pigeon_blog`): a consumer repository in, a static site out, with
/// Zola's URLs (posts, pages, alias redirects, tags, feed, sitemap), root-relative links, every
/// problem reported at once, and the same bytes from the same input.
#[test]
fn blog_renders_a_consumer_repo() {
    use pigeon_blog::{Input, render};

    let site_toml = r#"
template = "blog@1"
features = ["math", "no-commit"]

[site]
title = "Example <Blog>"
description = "Notes."
intro = "Hi, I'm **Example**."
avatar = "/assets/a.png"
author_page = "/pages/about"
alternate_names = ["Ex"]

[[site.nav]]
title = "About"
link = "/pages/about"

[[site.nav]]
title = "Elsewhere"
link = "https://example.org/me"

[[site.icons]]
src = "/assets/i.png"
sizes = "192x192"
type = "image/png"
"#;
    let post = |date: &str, extra: &str, body: &str| {
        format!("+++\ntitle = \"Post {date}\"\ndate = {date}T10:00:00+00:00\n{extra}+++\n{body}\n")
    };
    let mut statics: std::collections::BTreeSet<String> = [
        "assets/a.png",
        "assets/i.png",
        "assets/images/site/favicon-32x32.png",
        "assets/images/site/favicon-16x16.png",
        "assets/images/site/apple-touch-icon.png",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let input = Input {
        site_toml: site_toml.into(),
        posts: vec![
            (
                "2024-05-01-older.md".into(),
                post(
                    "2024-05-01",
                    "[taxonomies]\ntags = [\"Travel Notes\"]\n",
                    "Old.",
                ),
            ),
            (
                "2025-02-03-newer.md".into(),
                post(
                    "2025-02-03",
                    "aliases = [\"changelog/newer\"]\n[taxonomies]\ntags = [\"Travel Notes\"]\n",
                    "## Hello\n\n## Hello\n\n[up](#hello)\n\n```rust\nlet a = 1 < 2;\n```\n",
                ),
            ),
        ],
        pages: vec![(
            "about.md".into(),
            "+++\ntitle = \"About\"\naliases = [\"pages/names\"]\n+++\nMe.\n".into(),
        )],
        timeline: None,
        statics: statics.clone(),
        base_url: "https://example.com/".into(),
        commit: "abc1234".into(),
        commit_year: 2026,
    };
    let out = render(&input).expect("renders");
    assert_eq!((out.template, out.version), ("blog@1", "1.0.0"));
    assert_eq!(out.digest.len(), 64);
    assert_eq!(
        render(&input).unwrap(),
        out,
        "the same input renders the same bytes"
    );

    let file = |p: &str| String::from_utf8(out.files[p].0.clone()).unwrap();
    for p in [
        "index.html",
        "posts/newer/index.html",
        "posts/older/index.html",
        "pages/about/index.html",
        "pages/names/index.html",
        "changelog/newer/index.html",
        "tags/index.html",
        "tags/travel-notes/index.html",
        "posts/posts_feed.xml",
        "sitemap.xml",
        "robots.txt",
        "manifest.json",
        "404.html",
        "assets/css/main.css",
        "assets/css/tokens.css",
        "assets/css/pigeon.css",
    ] {
        assert!(out.files.contains_key(p), "{p}");
    }
    assert_eq!(out.statics.len(), statics.len());

    // The home page: newest first by year, the intro, escaped text, the pigeon look, JSON-LD.
    let home = file("index.html");
    let (newer, older) = (
        home.find("&#x2F;posts&#x2F;newer&#x2F;").unwrap(),
        home.find("&#x2F;posts&#x2F;older&#x2F;").unwrap(),
    );
    assert!(newer < older && home.find(">2025<").unwrap() < home.find(">2024<").unwrap());
    assert!(home.contains("<p>Hi, I'm <strong>Example</strong>.</p>"));
    assert!(home.contains("<title>Example &lt;Blog&gt; — Notes.</title>"));
    assert!(home.contains("color-theme-pigeon") && home.contains("<h1 class=\"m-0\">"));
    assert!(
        home.contains("\"alternateName\": [\"Ex\"]")
            && home.contains("\"sameAs\": [\"https://example.org/me\"]")
    );
    assert!(
        home.contains("\"name\": \"Example \\u003cBlog>\""),
        "JSON-LD escapes <"
    );
    assert!(
        home.contains("katex@0.16.22") && !home.contains("abc1234"),
        "math on, commit off"
    );

    // A post: Zola's heading ids, root-relative anchors, code blocks, absolute canonical URL.
    let p = file("posts/newer/index.html");
    assert!(
        p.contains("<h2 id=\"hello\">Hello</h2>") && p.contains("<h2 id=\"hello-1\">Hello</h2>")
    );
    assert!(p.contains("<a href=\"/posts/newer/#hello\">up</a>"));
    assert!(p.contains("<pre><code data-lang=\"rust\">let a = 1 &lt; 2;\n</code></pre>"));
    assert!(p.contains("<link rel=\"canonical\" href=\"https:&#x2F;&#x2F;example.com&#x2F;posts&#x2F;newer&#x2F;\">"));
    assert!(
        p.contains("href=\"&#x2F;pages&#x2F;about\">Example &lt;Blog&gt;</a>"),
        "byline"
    );
    assert!(p.contains("2025 February 3"));

    // Aliases redirect, root-relative; tags list their posts.
    assert!(file("pages/names/index.html").contains("const target = \"/pages/about/\";"));
    let tag = file("tags/travel-notes/index.html");
    assert!(
        tag.contains("Tag: Travel Notes") && tag.contains("href=\"&#x2F;posts&#x2F;older&#x2F;\"")
    );
    assert!(tag.contains("content=\"Posts tagged &quot;Travel Notes&quot;.\""));

    // Feed, sitemap, robots, manifest.
    let feed = file("posts/posts_feed.xml");
    assert!(feed.contains("<updated>2025-02-03T10:00:00+00:00</updated>"));
    assert!(feed.find("/posts/newer/").unwrap() < feed.find("/posts/older/").unwrap());
    let map = file("sitemap.xml");
    assert!(map.contains("<loc>https://example.com/posts/newer/</loc>\n        <lastmod>2025-02-03T10:00:00Z</lastmod>"));
    assert!(
        map.contains("<loc>https://example.com/tags/travel-notes/</loc>") && !map.contains("names")
    );
    assert_eq!(
        file("robots.txt"),
        "User-agent: *\nAllow: /\n\nSitemap: https://example.com/sitemap.xml\n"
    );
    assert!(file("manifest.json").contains("\"type\": \"image/png\""));

    // Everything wrong is reported at once, by file, and nothing renders.
    let mut bad = input.clone();
    bad.site_toml = site_toml.replace(
        "features = [\"math\", \"no-commit\"]",
        "features = [\"sparkles\"]\nlayout = \"x\"",
    );
    assert!(
        render(&bad).unwrap_err()[0]
            .message
            .contains("unknown field `layout`")
    );
    bad.site_toml = site_toml.replace("\"math\", ", "\"sparkles\", ");
    bad.posts
        .push(("2025-01-01-mismatch.md".into(), post("2025-01-02", "", "x")));
    bad.posts
        .push(("Not Dated.md".into(), post("2025-01-02", "", "x")));
    bad.posts.push((
        "2025-03-03-taken.md".into(),
        post("2025-03-03", "aliases = [\"pages/names\"]\n", "x"),
    ));
    bad.pages.push((
        "extra.md".into(),
        "+++\ntitle = \"X\"\ncolour = \"red\"\n+++\n".into(),
    ));
    statics.remove("assets/a.png");
    statics.insert("robots.txt".into());
    bad.statics = statics;
    let problems: Vec<String> = render(&bad)
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    let has = |file: &str, words: &str| {
        problems
            .iter()
            .any(|p| p.starts_with(file) && p.contains(words))
    };
    assert!(
        has(".pigeon/site.toml", "`sparkles` is not a feature"),
        "{problems:#?}"
    );
    assert!(has(
        "content/posts/2025-01-01-mismatch.md",
        "is prefixed 2025-01-01, but its date is 2025-01-02"
    ));
    assert!(has("content/posts/Not Dated.md", "YYYY-MM-DD-slug.md"));
    assert!(has("content/pages/extra.md", "unknown field `colour`"));
    assert!(has(
        ".pigeon/site.toml",
        "avatar `/assets/a.png` is not under static/"
    ));
    assert!(has("static/robots.txt", "is generated by blog@1"));
    assert!(has("content/", "/pages/names/ is also"), "{problems:#?}");
}

/// Template versions are selected by the instance's pin: the newest carried version of
/// `site.toml`'s major that the pin allows, with a problem naming the carried versions when the
/// pin allows none, and a changelog that keeps the versioning rules.
#[test]
fn blog_template_versions_selected_by_pin() {
    use pigeon_blog::{Input, render, render_pinned};
    use pigeon_core::versions::{Component, Entry, Kind, Requirement, Version};

    let input = |template: &str| Input {
        site_toml: format!(
            "template = \"{template}\"\n\n[site]\ntitle = \"Example\"\ndescription = \"Notes.\"\n"
        ),
        statics: ["apple-touch-icon", "favicon-16x16", "favicon-32x32"]
            .iter()
            .map(|f| format!("assets/images/site/{f}.png"))
            .collect(),
        base_url: "https://example.com".into(),
        commit: "abc1234".into(),
        commit_year: 2025,
        ..Input::default()
    };
    let pinned = |template: &str, pin: &str| {
        let req = Requirement::parse(pin).expect("a requirement");
        render_pinned(&input(template), &|v| {
            Version::parse(v).is_ok_and(|v| req.matches(&v))
        })
    };

    for pin in ["^1", "=1.0.0"] {
        let out = pinned("blog@1", pin).expect("renders");
        assert_eq!(out.version, "1.0.0");
        assert_eq!(out.template, "blog@1");
        assert_eq!(
            out.digest,
            pigeon_blog::template_digest(&pigeon_blog::TEMPLATES[1])
        );
    }
    for pin in ["^2", "=1.0.1"] {
        let problems = pinned("blog@1", pin).expect_err("the pin allows none");
        assert!(
            problems.iter().any(|p| p.file == ".pigeon/site.toml"
                && p.message.contains("blog@1 versions 1.0.0")
                && p.message.contains("pin allows none")),
            "{problems:#?}"
        );
    }
    let problems = render(&input("blog@3")).expect_err("blog@3 is not carried");
    assert!(
        problems.iter().any(|p| p.file == ".pigeon/site.toml"
            && p.message.contains("this pigeon carries blog@2, blog@1")),
        "{problems:#?}"
    );
    assert_eq!(
        render(&input("blog@1")),
        render_pinned(&input("blog@1"), &|_| true)
    );

    let serves: Vec<&str> = pigeon_blog::TEMPLATES.iter().map(|t| t.version).collect();
    let mut blog = Component::new("blog", Kind::Template, serves[0]).serving(&serves);
    blog.changelog = pigeon_blog::CHANGELOG
        .iter()
        .map(|e| Entry {
            version: e.version.into(),
            breaking: e.breaking,
            summary: e.summary.into(),
            migration: e.migration.map(str::to_string),
        })
        .collect();
    assert_eq!(blog.problems(), Vec::<String>::new());
    assert_eq!(
        blog.changelog.last().map(|e| e.summary.as_str()),
        Some(pigeon_core::versions::BEGAN)
    );
}

/// A fictional `blog@2` site: the hero, two posts, a page, and the statics it names.
const BLOG2_TOML: &str = r#"template = "blog@2"
features = ["tags"]

[site]
title = "Sam Placeholder"
description = "Notes from a made-up life."
author_page = "/pages/about"

[site.hero]
image = "/assets/sam.png"
image_alt = "Sam, smiling"
headline = "Hi, I'm Sam. This is my digital notebook and"
line_break_after = "digital"
typed = ["time capsule", "portfolio", "proof I was here."]
bio = "I fix old bicycles in [Exampleton](https://example.org/town)."

[[site.hero.link]]
title = "Code"
href = "https://code.example.org/sam"

[[site.hero.link]]
title = "About"
href = "/pages/about"
"#;

/// Names and places beside the posts, and a switchable events track. Fictional.
const BLOG2_TIMELINE: &str = r#"[[track]]
id = "names"
label = "Names"
kind = "groups"
colour = "accent"
toggle = "fixed"

  [[track.group]]
  label = "Sam Placeholder"
  from = "2019-04"

  [[track.group]]
  label = "Robin Sample"
  from = "2015-01"
  to = "2019-04"

[[track]]
id = "places"
label = "Places"
kind = "spans"
colour = "green"
toggle = "off"
inside = "names"

  [[track.span]]
  label = "Exampleton"
  from = "2020-09"

[[track]]
id = "trips"
label = "Trips"
kind = "events"
colour = "blue"
toggle = "on"

  [[track.event]]
  title = "Ferry to Sampleford"
  date = "2023-05"
"#;

fn blog2_site() -> pigeon_blog::Input {
    let post = |date: &str, title: &str| {
        format!(
            "+++\ntitle = \"{title}\"\ndate = {date}\n[taxonomies]\ntags = [\"Bikes\"]\n+++\nA post.\n"
        )
    };
    pigeon_blog::Input {
        site_toml: BLOG2_TOML.into(),
        posts: vec![
            (
                "2025-09-10-road-bike.md".into(),
                post("2025-09-10", "Rebuilding a road bike"),
            ),
            (
                "2022-03-07-tubeless.md".into(),
                post("2022-03-07", "Tubeless tyres"),
            ),
        ],
        pages: vec![(
            "about.md".into(),
            "+++\ntitle = \"About\"\naliases = [\"pages/me\"]\n+++\nI am **Sam**.\n".into(),
        )],
        timeline: None,
        statics: [
            "assets/sam.png",
            "assets/images/site/favicon-32x32.png",
            "assets/images/site/favicon-16x16.png",
            "assets/images/site/apple-touch-icon.png",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        base_url: "https://sam.example.org/".into(),
        commit: "abc1234".into(),
        commit_year: 2026,
    }
}

/// `blog@2`: the hero (headline with its first line's break, typed words with the last one in
/// the HTML and the whole sentence for screen readers, bio, link buttons), the home page as a
/// timeline of the posts (fixed, orange, linked) plus the optional `content/timeline.toml`
/// tracks with their switch row, posts and pages in the new look, blog@1's other files at the
/// same URLs, the digest tied to the version, the pin, and dispatch through pigeon-sites.
/// `blog@1` renders exactly as before, a timeline file or not.
#[test]
fn blog2_renders_hero_and_timeline() {
    use pigeon_blog::{Input, render, render_pinned};

    let input = blog2_site();
    let out = render(&input).expect("renders");
    assert_eq!((out.template, out.version), ("blog@2", "2.0.2"));
    assert_eq!(out.digest, pigeon_blog::digest());
    assert_eq!(render(&input).unwrap(), out, "the same bytes");
    for p in [
        "index.html",
        "posts/road-bike/index.html",
        "posts/tubeless/index.html",
        "pages/about/index.html",
        "pages/me/index.html",
        "tags/index.html",
        "tags/bikes/index.html",
        "posts/posts_feed.xml",
        "sitemap.xml",
        "robots.txt",
        "manifest.json",
        "404.html",
        "assets/pigeon/blog.css",
        "assets/pigeon/blog.js",
        "assets/pigeon/timeline.css",
        "assets/pigeon/timeline.js",
        "assets/pigeon/mark.webp",
    ] {
        assert!(out.files.contains_key(p), "{p}");
    }
    assert!(!out.files.contains_key("assets/css/main.css"));
    let file =
        |out: &pigeon_blog::Output, p: &str| String::from_utf8(out.files[p].0.clone()).unwrap();

    // The hero.
    let home = file(&out, "index.html");
    assert!(home.contains(
        "<h1 class=\"ed-head\" aria-label=\"Hi, I&#39;m Sam. This is my digital notebook and proof I was here.\"><span aria-hidden=\"true\"><span class=\"l1\">Hi, I&#39;m Sam. This is my digital</span><br class=\"l1br\"> notebook and <em class=\"typed\" data-typed=\"[&quot;time capsule&quot;,&quot;portfolio&quot;,&quot;proof I was here.&quot;]\">proof I was here.</em><span class=\"caret\"></span></span></h1>"
    ), "{home}");
    assert!(home.contains("<img class=\"ed-pic\" src=\"/assets/sam.png\" alt=\"Sam, smiling\""));
    assert!(home.contains("<div class=\"ed-bio\"><p>I fix old bicycles in <a href=\"https://example.org/town\">Exampleton</a>.</p>"));
    assert!(home.contains("<a class=\"cbtn\" href=\"https://code.example.org/sam\" target=\"_blank\" rel=\"noopener\"><span class=\"v\">Code</span><span class=\"k\" aria-hidden=\"true\">↗</span></a><a class=\"cbtn\" href=\"/pages/about\"><span class=\"v\">About</span></a>"));
    assert!(home.contains("\"sameAs\": [\"https://code.example.org/sam\"]"));
    // The posts on the spine, fixed and orange, newest first; no switch row for one track.
    let tl = &home[home.find("<section class=\"tl\"").expect("the timeline")..];
    let (newer, older) = (
        tl.find("href=\"/posts/road-bike/\"").unwrap(),
        tl.find("href=\"/posts/tubeless/\"").unwrap(),
    );
    assert!(newer < older);
    assert!(
        tl.contains(
            "<li class=\"tl-c-orange\" data-track=\"posts\"><a href=\"/posts/road-bike/\">"
        )
    );
    assert!(!home.contains("class=\"layers\"") && !home.contains("<nav class=\"top"));
    // The scripts and stylesheets, and the footer on the page's edges.
    // Each is linked with `?v=` and a hash of the bytes served at that path, so a new version
    // of a file is a new URL.
    let v = |p: &str| pigeon_timeline::versioned(p, &out.files[p].0);
    for asset in [
        format!(
            "<link rel=\"stylesheet\" href=\"{}\">",
            v("assets/pigeon/blog.css")
        ),
        format!(
            "<link rel=\"stylesheet\" href=\"{}\">",
            v("assets/pigeon/timeline.css")
        ),
        format!(
            "<script src=\"{}\" defer></script>",
            v("assets/pigeon/timeline.js")
        ),
        format!(
            "<script src=\"{}\" defer></script>",
            v("assets/pigeon/blog.js")
        ),
    ] {
        assert!(home.contains(&asset), "{asset}");
    }
    let link = pigeon_timeline::versioned("assets/x.css", b"a {}");
    let (path, hash) = link.split_once("?v=").unwrap();
    assert_eq!(path, "/assets/x.css");
    assert!(hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(link, pigeon_timeline::versioned("assets/x.css", b"b {}"));
    assert!(
        !home.contains("href=\"/assets/pigeon/blog.css\""),
        "no bare link"
    );
    assert!(home.contains("<span class=\"foot-line\">© Sam Placeholder 2026 <span class=\"dot\" aria-hidden=\"true\">•</span> <a href=\"/posts/posts_feed.xml\">RSS</a></span>"));
    assert!(home.contains("Powered by <a class=\"pigeon\" href=\"https://pigeon.dev\"><img src=\"/assets/pigeon/mark.webp\" alt=\"\" width=\"18\" height=\"18\">Pigeon</a>"));
    assert_eq!(
        out.files["assets/pigeon/mark.webp"],
        (
            include_bytes!("../../src/core/assets/mark-head.webp").to_vec(),
            "image/webp"
        )
    );
    let css = file(&out, "assets/pigeon/blog.css");
    for token in [
        "--accent: #6A4C9C;",
        "--accent: #A992D9;",
        "--orange: #A9521D;",
        "--orange: #E28B4E;",
        "--green: #2F7A4F;",
        "--green: #6CCB93;",
    ] {
        assert!(css.contains(token), "{token}");
    }
    let js = file(&out, "assets/pigeon/blog.js");
    assert!(js.contains("prefers-reduced-motion: reduce") && js.len() < 4096);

    // A post and a page: breadcrumb home, byline, RSS and back links, the next post.
    let post = file(&out, "posts/road-bike/index.html");
    assert!(
        post.contains("<nav class=\"crumbs\" aria-label=\"Breadcrumb\"><a href=\"/\">Home</a>")
    );
    assert!(
        post.contains("By <a class=\"p-author h-card\" href=\"/pages/about\">Sam Placeholder</a>")
    );
    assert!(post.contains("<time class=\"dt-published\" datetime=\"2025-09-10T00:00:00+00:00\">10 September 2025</time>"));
    assert!(post.contains("<a class=\"btn btn-primary\" href=\"/posts/posts_feed.xml\">Subscribe via RSS</a><a class=\"btn\" href=\"/\">Back to all posts</a>"));
    assert!(
        post.contains(
            "<a class=\"r\" href=\"/posts/tubeless/\"><span class=\"label\">Older</span>"
        )
    );
    assert!(post.contains("<a href=\"/tags/bikes/\">#Bikes</a>"));
    assert!(
        post.contains("<link rel=\"canonical\" href=\"https://sam.example.org/posts/road-bike/\">")
    );
    assert!(!post.contains("timeline.js"));
    let page = file(&out, "pages/about/index.html");
    assert!(
        page.contains("<p>I am <strong>Sam</strong>.</p>")
            && page.contains("<a href=\"/\">Home</a>")
    );
    assert!(file(&out, "pages/me/index.html").contains("const target = \"/pages/about/\";"));
    assert!(file(&out, "posts/posts_feed.xml").contains("pigeon blog@2</generator>"));
    assert!(
        file(&out, "sitemap.xml").contains("<loc>https://sam.example.org/posts/tubeless/</loc>")
    );
    assert_eq!(file(&out, "404.html"), pigeon_blog::pages::not_found());

    // The data file's tracks beside the posts: names fixed (a label), places off and trips on
    // (switches), the side tracks left of the spine, the events tracks at the right edge.
    let with = Input {
        timeline: Some(BLOG2_TIMELINE.into()),
        ..input.clone()
    };
    let out2 = render(&with).expect("renders with the timeline");
    let home2 = file(&out2, "index.html");
    let row = &home2[home2.find("<div class=\"layers\"").expect("the switch row")..];
    let row = &row[..row.find("</div>").unwrap()];
    assert!(row.contains("<span class=\"lbl\" id=\"layers-lbl\">Show on the timeline</span><span class=\"lgrp\"><span class=\"tl-key fixed tl-c-accent\" data-track=\"names\" data-colour=\"accent\" title=\"Always shown\">Names</span><button type=\"button\" class=\"tl-key tl-c-green\" data-track=\"places\" data-colour=\"green\" aria-pressed=\"false\" disabled>Places</button></span><span class=\"lspine\" aria-hidden=\"true\"></span><span class=\"lev\"><span class=\"tl-key fixed tl-c-orange\" data-track=\"posts\" data-colour=\"orange\" title=\"Always shown\">Posts</span><button type=\"button\" class=\"tl-key tl-c-blue\" data-track=\"trips\" data-colour=\"blue\" aria-pressed=\"true\" disabled>Trips</button></span>"), "{row}");
    assert!(
        row.contains("style=\"--lside:calc(1 * 14rem + 1 * 12px)\""),
        "{row}"
    );
    assert!(
        !home2.contains("tl-keys"),
        "the blog's row replaces the timeline's key"
    );
    assert!(home2.contains("data-track=\"places\"") && home2.contains(">Exampleton<"));
    assert!(home2.contains("data-track=\"places\" data-col=\"0\" data-partner=\"names\""));
    assert!(home2.contains("Ferry to Sampleford") && home2.contains(">Robin Sample<"));
    assert_eq!(
        out2.files["posts/road-bike/index.html"],
        out.files["posts/road-bike/index.html"]
    );

    // The pin: blog@2 is its own major.
    let pinned = |pin: &str| {
        let req = pigeon_core::versions::Requirement::parse(pin).unwrap();
        render_pinned(&input, &|v| {
            pigeon_core::versions::Version::parse(v).is_ok_and(|v| req.matches(&v))
        })
    };
    assert_eq!(pinned("^2").unwrap(), out);
    assert!(
        pinned("^1")
            .unwrap_err()
            .iter()
            .any(|p| p.message.contains("blog@2 versions 2.0.2")
                && p.message.contains("pin allows none"))
    );

    // The digest covers every file blog@2 serves as it is, tied to its version here.
    let t = &pigeon_blog::TEMPLATES;
    assert_eq!(
        (t[0].name, t[0].version, t[1].name, t[1].version),
        ("blog@2", "2.0.2", "blog@1", "1.0.0")
    );
    assert_eq!(
        pigeon_blog::template_digest(&t[0]),
        "c401039aafaaf98720fd1bfcf3ae4632f3b20eed0cb3b4b7e036686443c59d04",
        "blog@2 changed its files: add a version and a CHANGELOG line in src/blog/src/lib.rs, then pin its digest here"
    );
    let c = &pigeon_blog::CHANGELOG[2];
    assert!(
        c.version == "2.0.0"
            && c.breaking
            && c.migration
                .is_some_and(|m| m.contains("[site.hero]") && m.contains("content/timeline.toml"))
    );

    // blog@1 ignores a timeline file: the same bytes.
    let mut v1 = input.clone();
    v1.site_toml =
        "template = \"blog@1\"\n\n[site]\ntitle = \"Sam\"\ndescription = \"Notes.\"\n".into();
    let a = render(&v1).expect("blog@1 renders");
    v1.timeline = Some(BLOG2_TIMELINE.into());
    assert_eq!(render(&v1).unwrap(), a);
    assert_eq!(a.digest, pigeon_blog::template_digest(&t[1]));

    // Through pigeon-sites: split picks up the data file, and the render is the blog's.
    use crate::sites_templates::{Parts, Template, split};
    let s = split(vec![
        (".pigeon/site.toml".into(), BLOG2_TOML.as_bytes().to_vec()),
        (
            "content/timeline.toml".into(),
            BLOG2_TIMELINE.as_bytes().to_vec(),
        ),
        (
            "content/posts/2025-09-10-road-bike.md".into(),
            with.posts[0].1.clone().into_bytes(),
        ),
        (
            "content/posts/2022-03-07-tubeless.md".into(),
            with.posts[1].1.clone().into_bytes(),
        ),
        (
            "content/pages/about.md".into(),
            with.pages[0].1.clone().into_bytes(),
        ),
        ("static/assets/sam.png".into(), vec![1]),
        (
            "static/assets/images/site/favicon-32x32.png".into(),
            vec![1],
        ),
        (
            "static/assets/images/site/favicon-16x16.png".into(),
            vec![1],
        ),
        (
            "static/assets/images/site/apple-touch-icon.png".into(),
            vec![1],
        ),
    ])
    .expect("sorted");
    assert_eq!(s.parts.timeline.as_deref(), Some(BLOG2_TIMELINE));
    let parts = Parts {
        base_url: with.base_url.clone(),
        commit: with.commit.clone(),
        commit_year: with.commit_year,
        ..s.parts
    };
    let via = crate::sites_templates::render(&parts, &|t, v| t == Template::Blog && v == "2.0.2")
        .expect("renders");
    assert_eq!(
        (via.kind, via.template, via.files),
        (Template::Blog, "blog@2", out2.files)
    );
}

/// What `blog@2` refuses, each with its file and line: unknown keys, a hero image not under
/// static/, unsafe links, a line break at no word, blog@1's features, bad timeline data, a data
/// track that takes the posts' id, a redaction named on the home page, and files it generates.
#[test]
fn blog2_problems_name_file_and_line() {
    use pigeon_blog::render;

    let problems = |input: &pigeon_blog::Input| -> Vec<String> {
        render(input)
            .expect_err("refused")
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    let has = |ps: &[String], want: &str| ps.iter().any(|p| p.contains(want));
    let with_toml = |toml: String| pigeon_blog::Input {
        site_toml: toml,
        ..blog2_site()
    };

    let ps = problems(&with_toml(
        BLOG2_TOML.replace("bio =", "colour = \"red\"\nbio ="),
    ));
    assert!(
        has(&ps, ".pigeon/site.toml: line 15: unknown field `colour`"),
        "{ps:#?}"
    );
    let ps = problems(&with_toml(
        BLOG2_TOML
            .replace("/assets/sam.png", "/assets/gone.png")
            .replace("https://code.example.org/sam", "javascript:alert(1)")
            .replace(
                "line_break_after = \"digital\"",
                "line_break_after = \"digi\"",
            )
            .replace("features = [\"tags\"]", "features = [\"tags\", \"fonts\"]"),
    ));
    for want in [
        ".pigeon/site.toml: line 10: site.hero.image `/assets/gone.png` is not under static/: add static/assets/gone.png",
        ".pigeon/site.toml: line 19: site.hero.link: `href` `javascript:alert(1)` must be",
        ".pigeon/site.toml: line 13: site.hero.line_break_after `digi` is not a word of the headline",
        ".pigeon/site.toml: line 2: features: `fonts` is not a feature of blog@2",
    ] {
        assert!(has(&ps, want), "{want}: {ps:#?}");
    }
    let ps = problems(&with_toml(BLOG2_TOML.replace("[site.hero]\n", "")));
    assert!(has(&ps, ".pigeon/site.toml: line"), "{ps:#?}");

    let data = |text: String| pigeon_blog::Input {
        timeline: Some(text),
        ..blog2_site()
    };
    let ps = problems(&data(BLOG2_TIMELINE.replace("2023-05", "2023-5")));
    assert!(
        has(
            &ps,
            "content/timeline.toml: line 36: `date`: `2023-5` is not a date"
        ),
        "{ps:#?}"
    );
    let ps = problems(&data(
        BLOG2_TIMELINE.replace("id = \"trips\"", "id = \"posts\""),
    ));
    assert!(
        has(
            &ps,
            "content/timeline.toml: line 29: track id `posts` is the blog's own"
        ),
        "{ps:#?}"
    );
    assert!(
        render(&data(BLOG2_TIMELINE.replace(
            "label = \"Robin Sample\"",
            "label = \"Robin Sample\"\n  redact = \"Robin\""
        )))
        .is_ok(),
        "a redaction named nowhere else renders"
    );
    let mut named = data(BLOG2_TIMELINE.replace(
        "label = \"Robin Sample\"",
        "label = \"Robin Sample\"\n  redact = \"Robin\"",
    ));
    named.site_toml = BLOG2_TOML.replace("I fix old bicycles", "Robin fixes old bicycles");
    let ps = problems(&named);
    assert!(
        has(
            &ps,
            "content/timeline.toml: line 12: the text this item redacts appears in /index.html"
        ),
        "{ps:#?}"
    );
    assert!(
        !ps.iter().any(|p| p.contains("Robin")),
        "problems leave the redacted text out"
    );
    let mut clash = blog2_site();
    clash.statics.insert("assets/pigeon/blog.css".into());
    let ps = problems(&clash);
    assert!(
        has(
            &ps,
            "static/assets/pigeon/blog.css: /assets/pigeon/blog.css is generated by blog@2"
        ),
        "{ps:#?}"
    );
}

/// `blog@2`'s safety: a template name is read one way (`blog@02` and `blog@+2` name nothing,
/// and never render blog@1's pages as blog@2); the bio's raw HTML is text and its unsafe links
/// keep only their words; a redaction holds on the home page, JSON-escaped, and its item's
/// label on every other file, split by markup; a single switchable track still gets its switch.
#[test]
fn blog2_template_names_bio_and_redactions() {
    use pigeon_blog::{Input, render};

    for name in ["blog@02", "blog@+2", "blog@2.0", "blog@ 2"] {
        assert!(!pigeon_blog::v2::names_v2(&format!(
            "template = \"{name}\"\n"
        )));
        let input = Input {
            site_toml: BLOG2_TOML.replace("\"blog@2\"", &format!("\"{name}\"")),
            ..blog2_site()
        };
        let ps = render(&input).expect_err("not a carried template");
        assert!(
            ps.iter().any(|p| p.message.contains(&format!(
                "template is `{name}`; this pigeon carries blog@2, blog@1"
            ))),
            "{name}: {ps:?}"
        );
    }
    assert_eq!(pigeon_blog::site::major_of("blog@2"), Some(2));
    assert_eq!(pigeon_blog::site::major_of("blog@10"), Some(10));
    assert_eq!(pigeon_blog::site::major_of("blog@01"), None);

    // The bio: raw HTML as text, an unsafe link as its words, safe links kept.
    let input = Input {
        site_toml: BLOG2_TOML.replace(
            "bio = \"I fix old bicycles in [Exampleton](https://example.org/town).\"",
            "bio = \"Hi <script>alert(1)</script> [Click](javascript:alert(1)) and [home](/pages/about) ![x](javascript:y)\"",
        ),
        ..blog2_site()
    };
    let home = String::from_utf8(
        render(&input).expect("renders").files["index.html"]
            .0
            .clone(),
    )
    .unwrap();
    let bio = &home[home.find("<div class=\"ed-bio\">").unwrap()..];
    let bio = &bio[..bio.find("</div>").unwrap()];
    assert_eq!(
        bio,
        "<div class=\"ed-bio\"><p>Hi &lt;script&gt;alert(1)&lt;/script&gt; Click and <a href=\"/pages/about\">home</a> x</p>\n"
    );

    // The home page refuses the redacted text in JSON-LD's escaped form; another file refuses the
    // item's label as written, split by markup.
    let quoted = BLOG2_TIMELINE.replace(
        "label = \"Robin Sample\"",
        "label = \"Bo \\\"Q\\\" Sample\"\n  redact = \"Bo \\\"Q\\\"\"",
    );
    let mut json = Input {
        timeline: Some(quoted.clone()),
        ..blog2_site()
    };
    assert!(render(&json).is_ok(), "named nowhere else");
    json.site_toml = BLOG2_TOML.replace(
        "author_page = \"/pages/about\"",
        "author_page = \"/pages/about\"\nalternate_names = [\"Bo \\\"Q\\\"\"]",
    );
    let ps = render(&json).expect_err("the JSON-LD names it");
    assert!(
        ps.iter().any(|p| p.file == "content/timeline.toml"
            && p.message
                .starts_with("line 12: the text this item redacts appears in /index.html")),
        "{ps:?}"
    );
    let robin = BLOG2_TIMELINE.replace(
        "label = \"Robin Sample\"",
        "label = \"Robin Sample\"\n  redact = \"Robin Sample\"",
    );
    let mut split = Input {
        timeline: Some(robin),
        ..blog2_site()
    };
    split.posts[1].1 = split.posts[1].1.replace("A post.", "I met *Robin* Sample.");
    let ps = render(&split).expect_err("a post names it");
    assert!(
        ps.iter()
            .any(|p| p.message.contains("appears in /posts/tubeless/index.html")),
        "{ps:?}"
    );
    assert!(
        !ps.iter().any(|p| p.message.contains("Robin")),
        "never printed"
    );

    // One switchable track and no posts: its switch is drawn.
    let lone = Input {
        posts: Vec::new(),
        timeline: Some(
            "[[track]]\nid = \"trips\"\nlabel = \"Trips\"\nkind = \"events\"\ncolour = \"blue\"\n\n  [[track.event]]\n  title = \"Ferry\"\n  date = \"2023-05\"\n"
                .into(),
        ),
        ..blog2_site()
    };
    let home = String::from_utf8(
        render(&lone).expect("renders").files["index.html"]
            .0
            .clone(),
    )
    .unwrap();
    assert!(home.contains("<div class=\"layers\"") && home.contains("data-track=\"trips\" data-colour=\"blue\" aria-pressed=\"true\" disabled>Trips</button>"));
}

/// `blog@2`'s redaction scope: the home page, where the timeline is drawn, must not name the
/// redacted text at all; every other file must not name the item as written, so a post may
/// quote someone else who shares the redacted first name.
#[test]
fn blog2_redaction_scope() {
    use pigeon_blog::{Input, render};

    let quinn = Input {
        timeline: Some(BLOG2_TIMELINE.replace(
            "label = \"Robin Sample\"",
            "label = \"Quinn Doe\"\n  redact = \"Quinn\"",
        )),
        ..blog2_site()
    };
    let in_post = |text: &str| {
        let mut input = quinn.clone();
        input.posts[1].1 = input.posts[1].1.replace("A post.", text);
        input
    };

    // Someone else of the same first name, in a post: not the item, so it renders.
    let out = render(&in_post("\"Patch it twice.\" — Quinn Adams")).expect("renders");
    assert!(
        String::from_utf8_lossy(&out.files["posts/tubeless/index.html"].0).contains("Quinn Adams")
    );

    // The item's label as written, in a post (in its text, split by markup): refused, naming
    // the post, and never printing the label.
    for text in ["I met Quinn Doe.", "I met *Quinn* Doe."] {
        let ps = render(&in_post(text)).expect_err("a post names the item");
        assert!(
            ps.iter().any(|p| p.file == "content/timeline.toml"
                && p.message.starts_with("line 12: ")
                && p.message.contains("appears in /posts/tubeless/index.html")),
            "{text}: {ps:?}"
        );
        assert!(
            !ps.iter()
                .any(|p| p.message.contains("Quinn") || p.message.contains("Doe")),
            "never printed: {ps:?}"
        );
    }

    // The home page still refuses the bare fragment.
    let mut home = quinn.clone();
    home.site_toml = BLOG2_TOML.replace("I fix old bicycles", "Quinn fixes old bicycles");
    let ps = render(&home).expect_err("the home page names the fragment");
    assert!(
        ps.iter().any(|p| p.file == "content/timeline.toml"
            && p.message
                .starts_with("line 12: the text this item redacts appears in /index.html")),
        "{ps:?}"
    );
    assert!(
        !ps.iter().any(|p| p.message.contains("/posts/")),
        "only the home page names the bare fragment: {ps:?}"
    );
}

/// The timeline's privacy and safety: a group's hidden months stay hidden in its children's
/// inherited dates; group and child labels (deduplicated against a sublabel); dates built in
/// code are checked and never panic; a span of more than 200 years is refused; overlap
/// messages honour `hide_month`; a redaction naming the timeline's own words says so; links
/// with a backslash are refused; JSON-escaped text counts as a leak.
#[test]
fn timeline_privacy_labels_and_safety() {
    use pigeon_timeline::{
        Colour, Date, Event, Items, Timeline, Toggle, Track, parse, redact, render_fragment,
        safe_link, validate,
    };

    let names = r#"[[track]]
id = "names"
label = "Names"
kind = "groups"
colour = "accent"
toggle = "fixed"
group_label = "Legal name"
child_label = "Common name"

  [[track.group]]
  label = "Sam Placeholder"
  sublabel = "legal name"
  from = "2016-11"
  hide_month = true

    [[track.group.span]]
    label = "Sammy"
    to = "2018-05"

  [[track.group]]
  label = "Robin Sample"
  from = "2012-03"
  to = "2016-11"
"#;
    let t = parse("t.toml", names).expect("parses");
    let html = render_fragment(&t).html;
    // The child inherits Nov 2016 from its hidden-month group: years only, and no month label.
    assert!(html.contains("<span class=\"t\">Sammy</span><span class=\"r\">2016 – 2018</span><span class=\"cl\">Common name</span>"), "{html}");
    assert!(
        html.contains("title=\"Sammy · 2016 – 2018 · Common name\""),
        "{html}"
    );
    assert!(!html.contains("<span>November</span>"));
    // The group's word replaces an equal sublabel; a solo group still shows it.
    assert!(html.contains("<span class=\"t\">Sam Placeholder</span><span class=\"r\">2016 – present</span><span class=\"gl\">Legal name</span>"), "{html}");
    assert!(html.contains("<span class=\"t\">Robin Sample</span><span class=\"r\">Mar 2012 – Nov 2016</span><span class=\"gl\">Legal name</span>"));
    assert!(pigeon_timeline::CSS.contains(".tl-gfoot:not(.tl-solo) .gl { color: var(--c); }"));
    let ps = parse(
        "t.toml",
        &names
            .replace("kind = \"groups\"", "kind = \"spans\"")
            .replace("[[track.group]]", "[[track.span]]")
            .replace(
                "    [[track.group.span]]\n    label = \"Sammy\"\n    to = \"2018-05\"\n",
                "",
            ),
    )
    .unwrap_err();
    assert!(
        ps.iter().any(|p| p
            .message
            .contains("`group_label` and `child_label` belong to a groups track")),
        "{ps:?}"
    );

    // Overlaps and inverted spans print years only for hidden months.
    let ps = parse(
        "t.toml",
        &names.replace(
            "to = \"2018-05\"",
            "from = \"2019-07\"\n    to = \"2018-05\"",
        ),
    )
    .unwrap_err();
    assert!(
        ps.iter().any(|p| p
            .message
            .contains("(`to = \"2018\"`) before it begins (`from = \"2019\"`)")),
        "{ps:?}"
    );

    // Dates built in code: checked, and rendering never panics.
    let event = |date: Date| Track {
        id: "e".into(),
        label: "E".into(),
        colour: Colour::Blue,
        toggle: Toggle::Fixed,
        items: Items::Events(vec![Event {
            title: "x".into(),
            date,
            href: None,
            hide_month: false,
            redact: None,
            line: None,
        }]),
        group_label: None,
        child_label: None,
        line: None,
    };
    let bad = Timeline {
        tracks: vec![event(Date {
            year: 2020,
            month: Some(13),
            day: Some(40),
        })],
    };
    let _ = render_fragment(&bad);
    assert!(
        validate("x", &bad)
            .iter()
            .any(|p| p.message.contains("there is no month 13"))
    );
    let empty = Timeline {
        tracks: vec![Track {
            items: Items::Events(Vec::new()),
            ..event(Date {
                year: 2020,
                month: None,
                day: None,
            })
        }],
    };
    assert!(
        render_fragment(&empty)
            .html
            .contains("<div class=\"tl-grid\" data-cols=\"0\"></div>")
    );
    let wide = Timeline {
        tracks: vec![
            event(Date {
                year: 1700,
                month: None,
                day: None,
            }),
            Track {
                id: "f".into(),
                ..event(Date {
                    year: 2020,
                    month: None,
                    day: None,
                })
            },
        ],
    };
    assert!(
        validate("x", &wide)
            .iter()
            .any(|p| p.message.contains("spans 320 years (1700 to 2020)")),
        "{:?}",
        validate("x", &wide)
    );

    // A redaction that is the timeline's own words says so; JSON escapes count.
    let own = names.replace(
        "label = \"Robin Sample\"",
        "label = \"Robin Always shown\"\n  redact = \"Always shown\"",
    );
    let ps = parse("t.toml", &own).unwrap_err();
    assert!(
        ps.iter()
            .any(|p| p.message.contains("words the timeline prints itself")),
        "{ps:?}"
    );
    assert!(redact::leaks(
        "<script>{\"n\": \"Bo \\\"Q\\\"\"}</script>",
        "Bo \"Q\""
    ));
    assert!(redact::leaks("<p>Bo <b>Q</b></p>", "Bo Q"));
    assert!(!redact::leaks("<p title=\"Always\">x</p>", "Al"));
    assert!(!safe_link("/\\evil.example") && !safe_link("/a\\b") && safe_link("/a/b"));
}

/// A record with one site on the platform subdomain `notes`, for the sign-in scenarios.
fn sites_auth_record() -> pigeon_capabilities::instances::record::Instance {
    use pigeon_capabilities::instances::record::{Instance, Target};
    let mut notes: Instance = serde_json::from_value(pigeon_capabilities::instances::template())
        .expect("the template is a record");
    notes.id = "notes".into();
    notes.title = "notes".into();
    notes.worker = Some("notes".into());
    notes.zones.clear();
    notes.sites[0].bucket = "notes-site".into();
    notes.sites[0].build = None;
    notes.sites[0].targets = vec![Target::Subdomain {
        label: "notes".into(),
    }];
    notes
}

/// A site that does not opt in behaves as before: its record has no `auth` or `allow`, its host
/// entry has none, and the gate passes everything, `/_pigeon/` paths and POSTs included.
#[test]
fn sites_auth_off_by_default() {
    use pigeon_core::site_auth::{Gate, config_of, gate};

    let notes = sites_auth_record();
    let text = serde_json::to_value(&notes).unwrap();
    assert!(text["sites"][0].get("auth").is_none() && text["sites"][0].get("allow").is_none());
    assert_eq!(
        serde_json::from_value::<pigeon_capabilities::instances::record::Instance>(text).unwrap(),
        notes
    );
    let entry = json!({ "host": "notes.pigeon.dev", "instance": "notes", "upstream": "https://x.workers.dev" });
    assert!(config_of(&entry).is_none());
    let other = json!({ "host": "notes.pigeon.dev", "auth": "password", "allow": ["usr_fake1"] });
    assert!(config_of(&other).is_none());
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/_pigeon/sign-in"),
        ("GET", "/_pigeon/passkey.js"),
        ("POST", "/_pigeon/sign-in/finish"),
        ("POST", "/anything"),
    ] {
        assert_eq!(
            gate(None, method, path, false),
            Gate::Pass,
            "{method} {path}"
        );
    }
}

/// On a gated host every path needs a session, assets included; the reserved paths are
/// reachable; a sign-in's `next` stays on the host; and the record's rules hold.
#[test]
fn sites_auth_gates_every_path() {
    use pigeon_capabilities::instances::record::{Rules, Target, validate};
    use pigeon_core::site_auth::{Config, Gate, Reserved, config_of, gate, safe_next};

    let entry = json!({
        "host": "notes.pigeon.dev", "upstream": "https://x.workers.dev",
        "auth": "passkey", "allow": ["usr_fake1", "site"],
    });
    let config = config_of(&entry).expect("a gated host");
    assert_eq!(
        config,
        Config {
            allow: vec!["usr_fake1".into(), "site".into()]
        }
    );
    for path in [
        "/",
        "/post/a",
        "/assets/x.css",
        "/favicon.ico",
        "/_pigeon/other",
    ] {
        assert_eq!(
            gate(Some(&config), "GET", path, false),
            Gate::SignIn,
            "{path}"
        );
        assert_eq!(
            gate(Some(&config), "HEAD", path, false),
            Gate::SignIn,
            "{path}"
        );
        assert_eq!(
            gate(Some(&config), "POST", path, false),
            Gate::Unauthorized,
            "{path}"
        );
        assert_eq!(gate(Some(&config), "GET", path, true), Gate::Pass, "{path}");
    }
    for (method, path, which) in [
        ("GET", "/_pigeon/passkey.js", Reserved::Script),
        ("GET", "/_pigeon/sign-in", Reserved::SignInPage),
        ("POST", "/_pigeon/sign-in/begin", Reserved::SignInBegin),
        ("POST", "/_pigeon/sign-in/finish", Reserved::SignInFinish),
        ("GET", "/_pigeon/enrol", Reserved::EnrolPage),
        ("POST", "/_pigeon/enrol/begin", Reserved::EnrolBegin),
        ("POST", "/_pigeon/enrol/finish", Reserved::EnrolFinish),
        ("POST", "/_pigeon/sign-out", Reserved::SignOut),
    ] {
        assert_eq!(
            gate(Some(&config), method, path, false),
            Gate::Reserved(which),
            "{method} {path}"
        );
    }
    // `next` is a path on this host or "/".
    assert_eq!(safe_next("/post/a?x=1"), "/post/a?x=1");
    for bad in [
        "//evil.example",
        "/\\evil.example",
        "https://evil.example/",
        "evil.example",
        "",
        "/a\r\nSet-Cookie: x=1",
    ] {
        assert_eq!(safe_next(bad), "/", "{bad:?}");
    }

    // The record: only "passkey", a non-empty allow list, and only platform subdomains.
    let platform: pigeon_capabilities::instances::record::Instance =
        serde_json::from_value(json!({
            "id": "pigeon-security/platform", "title": "pigeon",
            "account": { "kind": "home" }, "zones": ["pigeon.dev"],
            "repo": { "kind": "artifacts", "namespace": "pigeon-security", "repo": "pigeon" }
        }))
        .unwrap();
    let reserved = pigeon_capabilities::instances::record::reserved_labels(
        &["platform.pigeon.dev".into(), "pigeon.dev".into()],
        "pigeon.dev",
    );
    let workers = vec!["pigeon-platform".to_string()];
    let rules = Rules {
        platform_zone: "pigeon.dev",
        reserved_labels: &reserved,
        reserved_workers: &workers,
        platform_worker: "pigeon-platform",
    };
    let check = |notes: &pigeon_capabilities::instances::record::Instance| {
        validate(notes, std::slice::from_ref(&platform), &rules)
    };
    let mut notes = sites_auth_record();
    assert_eq!(check(&notes), Vec::<String>::new());
    notes.sites[0].auth = Some("passkey".into());
    assert!(
        check(&notes).iter().any(|p| p.contains("allow")),
        "{:?}",
        check(&notes)
    );
    notes.sites[0].allow = vec!["usr_fake1".into()];
    assert_eq!(check(&notes), Vec::<String>::new());
    // The sign-in sits at `site.passkeys.<site>` (docs/plans/record-reshape.md).
    let text = serde_json::to_value(&notes).unwrap();
    let name = notes.sites[0].name.clone();
    assert!(text["sites"][0]["auth"].is_null());
    assert_eq!(
        text["site"]["passkeys"][&name],
        json!({ "allow": ["usr_fake1"] })
    );
    assert_eq!(
        serde_json::from_value::<pigeon_capabilities::instances::record::Instance>(text).unwrap(),
        notes
    );
    notes.sites[0].auth = Some("password".into());
    assert!(
        check(&notes)
            .iter()
            .any(|p| p.contains("must be \"passkey\""))
    );
    notes.sites[0].auth = Some("passkey".into());
    notes.sites[0].targets.push(Target::Preview);
    assert!(
        check(&notes)
            .iter()
            .any(|p| p.contains("platform subdomain"))
    );
}

/// A session ends at its expiry, and not before.
#[test]
fn sites_auth_session_expires() {
    use pigeon_core::site_auth::{
        COOKIE, SESSION_MS, clear_cookie, cookie_value, issue, session_key, set_cookie, verify,
    };

    let key = session_key(b"fake caller key", "notes.pigeon.dev");
    let now = 1_000_000;
    let value = issue(&key, "notes.pigeon.dev", "usr_fake1", now);
    let session = verify(&key, "notes.pigeon.dev", &value, now + 1).expect("a fresh session");
    assert_eq!(session.user_id, "usr_fake1");
    assert_eq!(session.expires_ms, now + SESSION_MS);
    assert!(verify(&key, "notes.pigeon.dev", &value, now + SESSION_MS - 1).is_some());
    assert!(verify(&key, "notes.pigeon.dev", &value, now + SESSION_MS).is_none());
    assert!(verify(&key, "notes.pigeon.dev", &value, now + SESSION_MS + 1).is_none());
    assert_eq!(SESSION_MS, 12 * 3_600_000);

    // The cookie: found among others, host-only, and cleared with Max-Age=0.
    let header = format!("a=1; {COOKIE}={value}; b=2");
    assert_eq!(cookie_value(Some(&header)), Some(value.as_str()));
    assert_eq!(cookie_value(Some("a=1")), None);
    assert_eq!(cookie_value(None), None);
    let set = set_cookie(&value);
    for part in [
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/",
        "Max-Age=43200",
    ] {
        assert!(set.contains(part), "{part}: {set}");
    }
    assert!(!set.contains("Domain") && set.starts_with("__Host-pigeon-site="));
    assert!(clear_cookie().contains("Max-Age=0"));
}

/// A session belongs to one host: a cookie of a.pigeon.dev fails on b.pigeon.dev, a site user of
/// a is not let in on b, a service user never, and a changed cookie fails.
#[test]
fn sites_auth_session_is_host_scoped() {
    use pigeon_core::site_auth::{
        Config, allowed, issue, session_key, split_subject, subject, verify,
    };

    let caller = b"fake caller key";
    let (key_a, key_b) = (
        session_key(caller, "a.pigeon.dev"),
        session_key(caller, "b.pigeon.dev"),
    );
    assert_ne!(key_a, key_b);
    let now = 5_000;
    let value = issue(
        &key_a,
        "a.pigeon.dev",
        &subject("site:a.pigeon.dev", "usr_fake1"),
        now,
    );
    let session = verify(&key_a, "a.pigeon.dev", &value, now).expect("valid on a");
    assert_eq!(
        split_subject(&session.user_id),
        Some(("site:a.pigeon.dev", "usr_fake1"))
    );
    assert!(verify(&key_b, "b.pigeon.dev", &value, now).is_none());
    assert!(
        verify(&key_a, "b.pigeon.dev", &value, now).is_none(),
        "even with a's key"
    );

    // A changed cookie: another user, a longer expiry, or another signature.
    let parts: Vec<&str> = value.split('.').collect();
    let other_user = issue(&key_a, "a.pigeon.dev", "usr_fake2", now);
    let forged = format!(
        "{}.{}.{}.{}",
        other_user.split('.').next().unwrap(),
        parts[1],
        parts[2],
        parts[3]
    );
    assert!(verify(&key_a, "a.pigeon.dev", &forged, now).is_none());
    let longer = format!("{}.{}.{}9.{}", parts[0], parts[1], parts[2], parts[3]);
    assert!(verify(&key_a, "a.pigeon.dev", &longer, now).is_none());
    let last = if value.ends_with('0') { '1' } else { '0' };
    let flipped = format!("{}{last}", &value[..value.len() - 1]);
    assert!(verify(&key_a, "a.pigeon.dev", &flipped, now).is_none());
    for junk in ["", "a.b.c", "x.y.z.w", &format!("{value}.extra")] {
        assert!(
            verify(&key_a, "a.pigeon.dev", junk, now).is_none(),
            "{junk:?}"
        );
    }

    // Who is allowed: a listed standard user anywhere; "site" only the host's own site users.
    let listed = Config {
        allow: vec!["usr_fake1".into(), "site".into()],
    };
    assert!(allowed(&listed, "a.pigeon.dev", "usr_fake1", "standard"));
    assert!(allowed(
        &listed,
        "a.pigeon.dev",
        "usr_fake1",
        "site:a.pigeon.dev"
    ));
    assert!(allowed(
        &listed,
        "a.pigeon.dev",
        "usr_fake9",
        "site:a.pigeon.dev"
    ));
    assert!(!allowed(
        &listed,
        "b.pigeon.dev",
        "usr_fake9",
        "site:a.pigeon.dev"
    ));
    assert!(!allowed(
        &listed,
        "b.pigeon.dev",
        "usr_fake1",
        "site:a.pigeon.dev"
    ));
    assert!(!allowed(&listed, "a.pigeon.dev", "usr_fake9", "standard"));
    assert!(!allowed(&listed, "a.pigeon.dev", "usr_fake1", "service"));
    assert!(!allowed(&listed, "a.pigeon.dev", "usr_fake9", "service"));
    let none = Config { allow: Vec::new() };
    assert!(!allowed(&none, "a.pigeon.dev", "usr_fake1", "standard"));
}

/// The sites deploy's pure parts: a repository tarball as GitHub serves one (a top folder, gzip)
/// read into its files, sorted into what the renderer reads, with the commit's year.
#[test]
fn sites_deploy_reads_a_repository_tarball() {
    let dir = std::env::temp_dir().join(format!("pigeon-tarball-{}", std::process::id()));
    let top = dir.join("example-owner-incumbent-a-2787e52");
    for d in [
        ".pigeon",
        "content/posts",
        "content/pages",
        "static/assets/img",
    ] {
        std::fs::create_dir_all(top.join(d)).unwrap();
    }
    std::fs::write(top.join(".pigeon/site.toml"), "template = \"blog@1\"\n").unwrap();
    std::fs::write(
        top.join("content/posts/2026-01-02-a.md"),
        "+++\ntitle = \"A\"\n+++\n",
    )
    .unwrap();
    std::fs::write(
        top.join("content/pages/about.md"),
        "+++\ntitle = \"About\"\n+++\n",
    )
    .unwrap();
    std::fs::write(top.join("static/assets/img/a.png"), [0u8, 1, 2]).unwrap();
    std::fs::write(top.join("README.md"), "hi").unwrap();
    let gz = dir.join("repo.tar.gz");
    let ok = Command::new("tar")
        .args(["--mtime=@1795315200", "-czf"])
        .arg(&gz)
        .arg("-C")
        .arg(&dir)
        .arg("example-owner-incumbent-a-2787e52")
        .status()
        .unwrap();
    assert!(ok.success());
    let archive = pigeon_core::tarball::read(&std::fs::read(&gz).unwrap()).unwrap();
    assert_eq!(pigeon_core::tarball::year_of(archive.mtime), 2026);
    assert_eq!(archive.files.len(), 5);
    let s = pigeon_blog::repo::split(archive.files).unwrap();
    assert_eq!(s.site_toml.as_deref(), Some("template = \"blog@1\"\n"));
    assert_eq!((s.posts.len(), s.pages.len()), (1, 1));
    assert_eq!(
        s.statics,
        vec![("assets/img/a.png".to_string(), vec![0u8, 1, 2])]
    );
    assert_eq!(pigeon_core::tarball::year_of(951_782_400), 2000);
    assert!(pigeon_core::tarball::read(b"not gzip").is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The pigeon.dev apex pages (`pigeon_core::home`): routing, the home page, the architecture
/// page and the policy.
#[test]
fn sites_apex_pages() {
    use pigeon_core::home::{self, Route};
    let known = [
        ("/", Route::Home),
        ("/architecture", Route::Architecture),
        ("/architecture.json", Route::Json),
        ("/logo.png", Route::Logo),
        ("/mark/head.webp", Route::Asset(home::Asset::MarkHead)),
        ("/favicon-32.png", Route::Asset(home::Asset::Favicon)),
        (
            "/apple-touch-icon.png",
            Route::Asset(home::Asset::AppleTouch),
        ),
    ];
    for (p, want) in known {
        assert_eq!(home::route("GET", p), want);
        assert_eq!(home::route("HEAD", p), want);
        assert_eq!(home::route("POST", p), Route::MethodNotAllowed);
        assert_eq!(home::route("DELETE", p), Route::MethodNotAllowed);
    }
    for p in [
        "/nope",
        "//",
        "/architecture/",
        "",
        "/logo.png/",
        "/mark/",
        "/favicon.ico",
    ] {
        assert_eq!(home::route("GET", p), Route::NotFound, "{p}");
    }
    assert_eq!(home::route("POST", "/nope"), Route::NotFound);

    // `/platform` and `/platform/*` on the apex go to the console, path and query kept; core's
    // site.rs answers this with a 302 (pigeon-sites' apex.rs went after S1).
    let console = "https://platform.pigeon.dev/app";
    for (path, query, want) in [
        ("/platform", None, console.to_string()),
        ("/platform/", None, format!("{console}/")),
        (
            "/platform/pigeon-security%2Fplatform/inbox",
            None,
            format!("{console}/pigeon-security%2Fplatform/inbox"),
        ),
        (
            "/platform/pigeon.dev/ci",
            Some("tab=jobs&x=1"),
            format!("{console}/pigeon.dev/ci?tab=jobs&x=1"),
        ),
        ("/platform", Some("a=b"), format!("{console}?a=b")),
        ("/platform", Some(""), console.to_string()),
    ] {
        assert_eq!(
            home::console_redirect(path, query),
            Some(want),
            "{path} {query:?}"
        );
    }
    // Every other path is unaffected: no redirect, and the same route as before.
    for p in [
        "/",
        "/architecture",
        "/architecture.json",
        "/logo.png",
        "/mark/head.webp",
        "/platformx",
        "/platform.json",
        "/app",
        "/x/platform",
        "",
    ] {
        assert_eq!(home::console_redirect(p, Some("q=1")), None, "{p}");
    }
    assert_eq!(home::route("GET", "/platform"), Route::NotFound);
    // The images are real and small: the mark's artwork, the favicon and the touch icon.
    for a in home::Asset::ALL {
        let b = a.bytes();
        let magic: &[u8] = if a.content_type() == "image/webp" {
            b"RIFF"
        } else {
            b"\x89PNG"
        };
        assert!(b.starts_with(magic), "{}", a.path());
        assert!(b.len() < 40_000, "{} is {} bytes", a.path(), b.len());
    }
    let build = home::Build {
        commit: "0123456789abcdef",
        digest: "a1b2c3d4",
    };
    let stamp = "<span>0123456789ab · digest a1b2c3d4</span>";
    let h = home::home_html(Some(build));
    // One primary action, the console; no sign-up, no scripts, no web fonts.
    assert!(h.contains(
        "<a class=\"btn btn-primary\" href=\"https://platform.pigeon.dev/app\">Open console "
    ));
    assert!(h.contains("↗"));
    assert!(!h.contains("<form") && !h.contains("<script") && !h.contains("@font-face"));
    assert!(h.contains("<a href=\"/\" aria-current=\"page\">Overview</a>"));
    assert!(h.contains("<a href=\"/architecture\">Architecture</a>"));
    assert!(h.contains("<h1>Find the pattern. Act with confidence.</h1>"));
    assert!(h.contains("<span class=\"pill accent\">Invite only</span>"));
    assert!(h.contains("aria-label=\"Example of a pattern pigeon finds\""));
    assert!(h.contains("<span class=\"tag\">Example</span>"));
    assert!(h.contains("<a class=\"btn\" href=\"/architecture\">View architecture</a>"));
    assert!(h.contains("href=\"/architecture.json\""));
    assert!(h.contains(stamp));
    // The mark, the favicon and the touch icon come from the apex itself, as the policy allows.
    assert!(h.contains("url(\"/mark/head.webp\")"));
    assert!(h.contains("href=\"/favicon-32.png\"") && h.contains("href=\"/apple-touch-icon.png\""));
    // The console's tokens, by the system theme only; the old look is gone.
    assert!(h.contains("--accent: #B03A6A;") && h.contains("--accent: #E07FA8;"));
    assert!(h.contains("@media (prefers-color-scheme: dark)"));
    assert!(!h.contains("data-theme"));
    // One gradient: the hero's dotted ground, and nowhere else.
    assert_eq!(h.matches("radial-gradient").count(), 1);
    assert!(h.contains(".hero::before { content: \"\"; position: absolute; z-index: -1;"));
    assert!(h.contains("--dot: #D5D1DB;") && h.contains("--dot: #34333D;"));
    assert!(!h.contains("Inter Tight"));
    assert!(!h.contains("box-shadow") && !h.contains("color-mix"));
    assert!(!h.contains("data:image/svg+xml"));
    // Discreet: it reads as a money-records workspace and nothing more.
    let lower = h.to_lowercase();
    for word in ["abuse", "survivor", "safety", "victim", "domestic"] {
        assert!(!lower.contains(word), "{word}");
    }

    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
    let a = home::architecture_html(svg, build);
    assert!(a.contains("<a href=\"/architecture\" aria-current=\"page\">Architecture</a>"));
    assert!(a.contains("<span class=\"label\">Architecture</span><h1>Diagram</h1>"));
    assert!(a.contains(&format!(
        "data:image/svg+xml;base64,{}",
        pigeon_core::git::base64(svg.as_bytes())
    )));
    assert!(!a.contains("<svg"), "the drawing is an image, not HTML");
    assert!(!a.contains("<h2>Workers</h2>"));
    assert!(a.contains(stamp));
    let escaped = home::architecture_html(
        svg,
        home::Build {
            commit: "<b>",
            digest: "<i>",
        },
    );
    assert!(escaped.contains("<span>&lt;b&gt; · digest &lt;i&gt;</span>"));
    assert!(home::home_html(None).contains("<span>Deployment metadata unavailable</span>"));
    let u = home::unavailable_html(None);
    assert!(u.contains("The architecture is not available right now."));
    assert!(u.contains("<a href=\"/architecture\" aria-current=\"page\">Architecture</a>"));
    assert!(home::unavailable_html(Some(build)).contains(stamp));
    assert!(!home::CSP.contains("script-src"));
    assert!(home::CSP.contains("frame-ancestors 'none'"));
}

#[test]
fn site_object_staging_bounds_parallel_writes_and_drains_failed_batches() {
    use pigeon_core::r2::put_in_batches;
    use std::cell::Cell;
    use std::future::{Future, poll_fn};
    use std::task::{Context, Poll, Waker};

    for failure in [None, Some(0)] {
        let started = Cell::new(0);
        let completed = Cell::new(0);
        let release = Cell::new(false);
        let mut context = Context::from_waker(Waker::noop());
        let writes = put_in_batches(0..7, |index| {
            let started = &started;
            let completed = &completed;
            let release = &release;
            async move {
                started.set(started.get() + 1);
                poll_fn(|_| {
                    if release.get() || failure == Some(index) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                completed.set(completed.get() + 1);
                if failure == Some(index) {
                    Err(index)
                } else {
                    Ok(())
                }
            }
        });
        let mut writes = std::pin::pin!(writes);
        assert_eq!(writes.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(started.get(), 4);
        assert_eq!(completed.get(), usize::from(failure.is_some()));

        release.set(true);
        assert_eq!(
            writes.as_mut().poll(&mut context),
            Poll::Ready(failure.map_or(Ok(()), Err))
        );
        let expected = if failure.is_some() { 4 } else { 7 };
        assert_eq!(started.get(), expected);
        assert_eq!(completed.get(), expected);
    }
}

/// The sender path `Remote::call` takes for a global-connector call (no instance endpoint): the
/// targeted declaration, then the context, then the approved record's binding. `None` is the
/// platform (legacy) envelope; an error is a refusal before any request is sent.
fn global_send(
    worker: &str,
    capability: &str,
    supported: bool,
    tool: &str,
    args: &Value,
    record: Option<&pigeon_capabilities::instances::record::Instance>,
) -> Result<Option<(pigeon_contract::WorkerContext, Value)>, String> {
    use pigeon_capabilities::instances::tools::{bind_global, global_target};
    use pigeon_capabilities::remote::global_context;
    let Some((target, id)) = global_target(capability, tool, args)? else {
        return Ok(None);
    };
    let Some(context) = global_context(worker, supported, target, id)? else {
        return Ok(None);
    };
    Ok(Some((context, bind_global(id, record, tool, args)?)))
}

fn publishing_record(publishing: Value) -> pigeon_capabilities::instances::record::Instance {
    serde_json::from_value(json!({
        "id":"sandbox","title":"Sandbox","version":4,
        "account":{"kind":"linked","account_id":"fixture"},
        "repo":{"kind":"github","full_name":"example/sandbox","installation":12},
        "sites":[{"name":"primary","bucket":"sandbox-site"}],
        "publishing": publishing
    }))
    .unwrap()
}

/// A global-connector `site_deploy` or `site_rollback` naming an approved instance is signed
/// for pigeon-sites and that instance, as the instance endpoint signs it, so Sites takes its
/// typed `sites_scope` callbacks rather than the legacy ones.
#[test]
fn global_site_deploy_and_rollback_are_signed_for_the_approved_instance() {
    let record = publishing_record(json!({"state":"enabled","site":"primary"}));
    for (tool, args) in [
        ("site_deploy", json!({"instance":"sandbox","rev":"main"})),
        ("site_deploy", json!({"instance":"sandbox"})),
        (
            "site_rollback",
            json!({"instance":"sandbox","release":"r1"}),
        ),
    ] {
        let (context, bound) =
            global_send("pigeon-sites", "sites", true, tool, &args, Some(&record))
                .unwrap()
                .unwrap_or_else(|| panic!("{tool} was sent legacy"));
        assert_eq!(context.recipient, "pigeon-sites");
        assert_eq!(context.instance.as_deref(), Some("sandbox"));
        assert_eq!(bound, args, "{tool}");

        // Nested `call` reaches the same path with the same arguments.
        let outer = json!({"tool": tool, "args": args});
        let (name, inner) = pigeon_capabilities::dispatch::requested(&outer).unwrap();
        let nested = global_send("pigeon-sites", "sites", true, name, &inner, Some(&record))
            .unwrap()
            .unwrap();
        assert_eq!(nested, (context, bound));
    }
}

/// Unknown or unapproved instances, arguments outside the registration, and a Sites Worker
/// without context support are refused before anything is sent, with no legacy fallback.
#[test]
fn global_site_calls_refuse_unapproved_targets_and_old_receivers_before_sending() {
    let enabled = publishing_record(json!({"state":"enabled","site":"primary"}));
    let disabled = publishing_record(json!({"state":"disabled"}));
    let deploy = json!({"instance":"sandbox","rev":"main"});
    let refused = |supported, tool, args: &Value, record| {
        global_send("pigeon-sites", "sites", supported, tool, args, record).unwrap_err()
    };

    let why = refused(true, "site_deploy", &deploy, None);
    assert!(why.contains("no approved instance `sandbox`"), "{why}");
    let other = json!({"instance":"elsewhere","rev":"main"});
    let why = refused(true, "site_deploy", &other, Some(&enabled));
    assert!(why.contains("no approved instance `elsewhere`"), "{why}");
    let rollback = json!({"instance":"sandbox","release":"r1"});
    for (tool, args) in [("site_deploy", &deploy), ("site_rollback", &rollback)] {
        let why = refused(true, tool, args, Some(&disabled));
        assert!(why.contains("unavailable on this instance"), "{why}");
        // An old Sites manifest is refused even for an approved instance.
        let why = refused(false, tool, args, Some(&enabled));
        assert!(why.contains("pigeon-sites does not advertise"), "{why}");
    }
    let wider = json!({"instance":"sandbox","rev":"main","bucket":"other"});
    let why = refused(true, "site_deploy", &wider, Some(&enabled));
    assert!(why.contains("`bucket`"), "{why}");
    let why = refused(true, "site_deploy", &json!({"instance": 7}), Some(&enabled));
    assert!(why.contains("`instance`"), "{why}");
}

/// Calls that name no instance, and tools that are not instance-targeted, keep the platform path.
#[test]
fn global_calls_without_an_instance_target_stay_on_the_platform_path() {
    let enabled = publishing_record(json!({"state":"enabled","site":"primary"}));
    for supported in [true, false] {
        for (capability, tool, args) in [
            ("sites", "site_deploy", json!({"rev":"main"})),
            ("sites", "site_rollback", json!({"release":"r1"})),
            ("sites", "site_render", json!({"instance":"sandbox"})),
            ("models", "site_deploy", json!({"instance":"sandbox"})),
        ] {
            assert_eq!(
                global_send(
                    "pigeon-sites",
                    capability,
                    supported,
                    tool,
                    &args,
                    Some(&enabled)
                ),
                Ok(None),
                "{capability} {tool}"
            );
        }
    }
}

/// CI keeps its behaviour: explicit instance reads are signed when the gateway supports context
/// and the record enables CI; an older gateway keeps the legacy envelope.
#[test]
fn global_ci_reads_keep_their_instance_targeting() {
    use pigeon_capabilities::instances::record::Instance;
    let record: Instance = serde_json::from_value(json!({
        "id":"platform","title":"CI","account":{"kind":"home"},
        "repo":{"kind":"artifacts","namespace":"example","repo":"project"},
        "ci":{"state":"enabled","jobs":["test"]}
    }))
    .unwrap();
    let gateway = "pigeon-ci-gateway";
    let read = json!({"instance":"platform","commit":"abc"});
    let (context, bound) = global_send(gateway, "ci", true, "ci_jobs", &read, Some(&record))
        .unwrap()
        .unwrap();
    assert_eq!(context.recipient, gateway);
    assert_eq!(context.instance.as_deref(), Some("platform"));
    assert_eq!(bound, read);
    assert_eq!(
        global_send(gateway, "ci", false, "ci_jobs", &read, Some(&record)),
        Ok(None)
    );
    for (tool, args) in [
        ("ci_status", json!({"id":"job"})),
        ("ci_submit", read.clone()),
    ] {
        assert_eq!(
            global_send(gateway, "ci", true, tool, &args, Some(&record)),
            Ok(None)
        );
    }
    assert!(
        global_send(
            gateway,
            "ci",
            true,
            "ci_jobs",
            &json!({"instance":null}),
            None
        )
        .is_err()
    );
    let wider = json!({"instance":"platform","repo":"other"});
    assert!(global_send(gateway, "ci", true, "ci_jobs", &wider, Some(&record)).is_err());
    assert!(global_send(gateway, "ci", true, "ci_jobs", &read, None).is_err());
    let mut disabled = record.clone();
    disabled.ci = None;
    assert!(global_send(gateway, "ci", true, "ci_jobs", &read, Some(&disabled)).is_err());
}

/// The former home landing's content (`tests/smoke/fixtures/landing/`, what `site/` held before
/// it moved to `branding@1`), as the landing renderer reads it.
fn landing_site() -> pigeon_landing::Input {
    pigeon_landing::Input {
        site_toml: include_str!("fixtures/landing/site.toml").into(),
        index: Some(include_str!("fixtures/landing/index.toml").into()),
        commit: "abc1234".into(),
        ..pigeon_landing::Input::default()
    }
}

/// Every `on…=` attribute in an HTML text's tags: event handlers, which no landing page may
/// carry.
fn event_handlers(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut found = Vec::new();
    for tag in lower.split('<').skip(1) {
        let tag = tag.split('>').next().unwrap_or_default();
        for word in tag.split(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'') {
            if word.starts_with("on") && word.contains('=') {
                found.push(word.to_string());
            }
        }
    }
    found
}

/// The former pigeon.dev landing page as `landing@1` content (the fixture): it renders the shipped home
/// page's copy, the same `<main>` as `pigeon_core::home` byte for byte, with the same
/// stylesheet and images, no scripts and no event handlers, and nothing but a money-records
/// workspace.
#[test]
fn landing_template_renders_the_home_landing() {
    use pigeon_core::home;

    let out = pigeon_landing::render(&landing_site()).expect("the home landing renders");
    assert_eq!((out.template, out.version), ("landing@1", "1.1.0"));
    assert_eq!(out.digest, pigeon_landing::digest());
    assert_eq!(
        out.files.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "404.html",
            "apple-touch-icon.png",
            "assets/pigeon.css",
            "favicon-32.png",
            "index.html",
            "mark/head.webp"
        ]
    );
    let text = |p: &str| String::from_utf8(out.files[p].0.clone()).unwrap();
    let index = text("index.html");
    for copy in [
        "<h1>Find the pattern. Act with confidence.</h1>",
        "<span class=\"pill accent\">Invite only</span>",
        "<li><h3>Bring it in</h3>",
        "<li><h3>See what repeats</h3>",
        "<li><h3>Keep a clear record</h3>",
        "<tr><th>Sign-in</th><td>Passkeys on your own device. No passwords to guess or reset.</td><td class=\"st\"><span class=\"pill ok\">Live</span></td></tr>",
        "<tr><th>Originals</th><td>Files are stored by their content and never edited, so a record can always be traced back.</td><td class=\"st\"><span class=\"pill warn\">In testing</span></td></tr>",
        "<tr><th>Email in</th><td>A private address per person for forwarding messages and receipts.</td><td class=\"st\"><span class=\"pill\">Planned</span></td></tr>",
        "<span class=\"tag\">Example</span>",
        "<td class=\"num muted\">—</td>",
        "<a href=\"/\" aria-current=\"page\">Overview</a><a href=\"/architecture\">Architecture</a>",
        "<a class=\"btn btn-primary\" href=\"https://platform.pigeon.dev/app\">Open console <span aria-hidden=\"true\">↗</span></a>",
        "<link rel=\"stylesheet\" href=\"/assets/pigeon.css\">",
        "<span>abc1234</span>",
    ] {
        assert!(index.contains(copy), "{copy}");
    }
    // The same page as the apex serves today: the content between the top bar and the footer,
    // byte for byte, and one stylesheet and one set of images for both.
    let main = |h: &str| {
        let start = h.find("<main id=\"main\">").expect("a main");
        let end = h.find("</main>").expect("a main's end");
        h[start..end].to_string()
    };
    assert_eq!(main(&index), main(&home::home_html(None)));
    assert_eq!(text("assets/pigeon.css"), pigeon_landing::CSS);
    assert!(home::home_html(None).contains(pigeon_landing::CSS));
    for (path, bytes, _) in pigeon_landing::ASSETS {
        let home::Route::Asset(asset) = home::route("GET", &format!("/{path}")) else {
            panic!("/{path} is an apex image");
        };
        assert_eq!(asset.bytes(), bytes, "{path}");
        assert_eq!(out.files[path].0, bytes);
    }
    assert!(text("404.html").contains("Page not found"));
    // No scripts, ever, in any page or the stylesheet; and discreet.
    let words = ["abuse", "survivor", "safety", "victim", "domestic"];
    for (path, (bytes, kind)) in &out.files {
        if !kind.starts_with("text/") {
            continue;
        }
        let body = String::from_utf8(bytes.clone()).unwrap();
        let lower = body.to_lowercase();
        assert!(!lower.contains("<script"), "{path}");
        assert!(!lower.contains("javascript:"), "{path}");
        assert_eq!(event_handlers(&body), Vec::<String>::new(), "{path}");
        for word in words {
            assert!(!lower.contains(word), "{path}: {word}");
        }
    }
    for source in [
        include_str!("fixtures/landing/site.toml"),
        include_str!("fixtures/landing/index.toml"),
    ] {
        for word in words {
            assert!(!source.to_lowercase().contains(word), "{word}");
        }
    }
}

/// `landing@1`'s digest covers its stylesheet (the console's tokens, from the apex's
/// home.css) and its images, and is tied to its version here: a change to either is a new
/// template version with a changelog line, then a new digest below.
#[test]
fn landing_template_digest_tied_to_version() {
    use pigeon_core::versions::{Component, Entry, Kind};

    let pinned = [(
        "1.1.0",
        "e07231b78d16fe66fcf6d3752491ef07ef635a4e58ca9c9ce08140e9f4857c55",
    )];
    assert_eq!(pigeon_landing::TEMPLATES.len(), pinned.len());
    for (t, (version, digest)) in pigeon_landing::TEMPLATES.iter().zip(pinned) {
        assert_eq!(t.version, version);
        assert_eq!(
            pigeon_landing::template_digest(t),
            digest,
            "landing@{} {version} changed its stylesheet or images: add a version and a \
             CHANGELOG line in src/landing/src/lib.rs, then pin its digest here",
            t.major
        );
    }
    assert!(pigeon_landing::CSS.contains("--accent: #B03A6A;"));
    assert_ne!(
        pigeon_landing::renderer_digest(),
        pigeon_blog::renderer_digest()
    );

    let serves: Vec<&str> = pigeon_landing::TEMPLATES
        .iter()
        .map(|t| t.version)
        .collect();
    let mut landing = Component::new("landing", Kind::Template, serves[0]).serving(&serves);
    landing.changelog = pigeon_landing::CHANGELOG
        .iter()
        .map(|e| Entry {
            version: e.version.into(),
            breaking: e.breaking,
            summary: e.summary.into(),
            migration: e.migration.map(str::to_string),
        })
        .collect();
    assert_eq!(landing.problems(), Vec::<String>::new());
    assert_eq!(
        landing.changelog.last().map(|e| e.summary.as_str()),
        Some(pigeon_core::versions::BEGAN)
    );
    assert_eq!(landing.version.to_string(), pigeon_landing::VERSION);
}

/// What `landing` refuses: links that are not a site path, a fragment or an http(s) or mailto
/// URL; unknown keys and tones; a missing home page; uncarried majors and pins that allow
/// nothing; files under static/ the template generates. Markdown pages render with raw HTML
/// shown as text.
#[test]
fn landing_template_problems_and_pages() {
    use pigeon_landing::{Problem, render, render_pinned};

    let has = |problems: &[Problem], file: &str, text: &str| {
        problems
            .iter()
            .any(|p| p.file == file && p.message.contains(text))
    };
    let mut bad = landing_site();
    bad.site_toml = bad.site_toml.replace(
        "link = \"/architecture\"\n",
        "link = \"javascript:alert(1)\"\n",
    );
    bad.index = bad
        .index
        .map(|i| i.replace("highlight = true\n", "highlight = true\ncolour = 1\n"));
    let problems = render(&bad).expect_err("refused");
    assert!(
        has(&problems, ".pigeon/site.toml", "javascript:alert(1)"),
        "{problems:#?}"
    );
    assert!(
        has(&problems, "content/index.toml", "unknown field `colour`"),
        "{problems:#?}"
    );

    let mut bad = landing_site();
    bad.index = bad.index.map(|i| {
        i.replace("link = \"#how\"", "link = \"data:text/html,x\"")
            .replace("tone = \"warn\"", "tone = \"red\"")
    });
    bad.pages = vec![
        (
            "about.md".into(),
            "+++\ntitle = \"About\"\n+++\n\n[x](javascript:alert(1))\n".into(),
        ),
        ("Bad Name.md".into(), "+++\ntitle = \"x\"\n+++\n".into()),
    ];
    let problems = render(&bad).expect_err("refused");
    for (file, text) in [
        ("content/index.toml", "data:text/html,x"),
        ("content/index.toml", "tone `red`"),
        ("content/pages/about.md", "javascript:alert(1)"),
        ("content/pages/Bad Name.md", "lowercase"),
    ] {
        assert!(has(&problems, file, text), "{file}: {text}: {problems:#?}");
    }

    let mut no_index = landing_site();
    no_index.index = None;
    let problems = render(&no_index).expect_err("refused");
    assert!(has(
        &problems,
        "content/index.toml",
        "add content/index.toml"
    ));
    let mut clash = landing_site();
    clash.statics = ["assets/pigeon.css".to_string(), "robots.txt".to_string()].into();
    let problems = render(&clash).expect_err("refused");
    assert!(has(
        &problems,
        "static/assets/pigeon.css",
        "generated by landing@1"
    ));
    assert_eq!(problems.len(), 1);

    let mut two = landing_site();
    two.site_toml = two.site_toml.replace("landing@1", "landing@2");
    let problems = render(&two).expect_err("landing@2 is not carried");
    assert!(has(&problems, ".pigeon/site.toml", "carries no landing@2"));
    let problems = render_pinned(&landing_site(), &|v| v == "1.0.1").expect_err("pinned away");
    assert!(has(
        &problems,
        ".pigeon/site.toml",
        "landing@1 versions 1.1.0"
    ));
    let mut blog = landing_site();
    blog.site_toml = blog.site_toml.replace("landing@1", "blog@1");
    let problems = render(&blog).expect_err("not a landing");
    assert!(has(
        &problems,
        ".pigeon/site.toml",
        "not a landing template"
    ));

    let mut paged = landing_site();
    paged.pages = vec![(
        "about.md".into(),
        "+++\ntitle = \"About pigeon\"\n+++\n\nA <script>x</script> and <img src=x onerror=y>.\n\n- [Console](https://platform.pigeon.dev/app)\n".into(),
    )];
    paged.statics = ["robots.txt".to_string()].into();
    let out = render(&paged).expect("renders");
    let about = String::from_utf8(out.files["about/index.html"].0.clone()).unwrap();
    assert!(about.contains("<title>About pigeon · pigeon</title>"));
    assert!(about.contains("&lt;script&gt;x&lt;/script&gt;"));
    assert!(!about.to_lowercase().contains("<script") && !about.contains("<img"));
    assert_eq!(event_handlers(&about), Vec::<String>::new());
    assert!(about.contains("<a href=\"https://platform.pigeon.dev/app\">Console</a>"));
    assert_eq!(out.statics, ["robots.txt"]);
    assert_eq!(render(&paged), render(&paged), "pure");
}

/// The repository's own `site/`: a neutral branding-template example in the shape of the pigeon.dev
/// page (whose own content is private), with its one static file, the story's placeholder photo.
fn branding_site(commit: &str) -> pigeon_branding::Input {
    pigeon_branding::Input {
        site_toml: include_str!("../../site/.pigeon/site.toml").into(),
        index: Some(include_str!("../../site/content/index.toml").into()),
        statics: ["story/placeholder.webp".to_string()].into(),
        commit: commit.into(),
    }
}

/// A small fictional `branding@1` page: one tile and one step of each kind it names.
fn branding_example() -> pigeon_branding::Input {
    pigeon_branding::Input {
        site_toml: r#"template = "branding@1"
[site]
title = "Example"
description = "An example page."
[footer]
text = "© 2026 Example Co."
alternate = "© 2026 Example Co., a fictional company"
link = { title = "example.com", url = "https://example.com" }
"#
        .into(),
        index: Some(
            r#"[hero]
wordmark = "example"
lines = ["Line one.", "Line two"]
words = ["apples.", "pears.", "plums."]
last_word = "figs."
intro = ["First part —\nsecond part.", "Second paragraph."]
status = "In testing"
contact = { label = "Write to us", email = "hi@example.com", subject = "Hello there" }

[features]
label = "What it does"
title = "Tiles"

[[features.tiles]]
title = "Merge"
text = "Lines merge."
visual = { kind = "merge", label = "Two lines merging", sources = ["one", "two"], caption = "merged" }

[[features.tiles]]
title = "Bars"
text = "One bar stands out."
visual = { kind = "anomaly", label = "Bars", values = [1, 1, 9, 1], note = "9× usual" }

[[features.tiles]]
title = "Excuses"
text = "Each extra amount has an excuse."
visual = { kind = "excuses", label = "Excuses", cap = 10, cap_label = "ten", access = "then", before = [1, 2], after = [2, 3, 4], excuses = [{ month = 2, amount = 5, text = "one", note = "a note" }] }

[steps]
label = "How"
title = "Two steps"

[[steps.items]]
number = "1"
title = "Files"
text = "Add files."
visual = { kind = "files", files = [{ type = "PDF", name = "A file" }], caption = "Drop here" }

[[steps.items]]
number = "2"
title = "Report"
text = "Make a report."
visual = { kind = "report", title = "A report", rows = [{ date = "1 Jan", text = "A row", ref = "1" }], sources = [{ ref = "1", text = "A source" }] }

[[steps.items]]
number = "3"
title = "Text"
text = "A step with no picture."

[familiar]
label = "Familiar?"
title = "Quotes"
quotes = ["One.", "Two."]
note_lead = "Lead."
note = "The note."

[outcomes]
label = "You get"
title = "Outcomes"
items = [{ title = "First", text = "One thing." }]
timeline = { title = "A timeline", tag = "example", events = [{ date = "1 Jan", text = "Something", source = "an email", flag = "odd" }, { date = "2 Jan", text = "Another", source = "a text" }] }

[before]
title = "Before"
items = [{ lead = "Lead.", text = "Text." }, { lead = "Help?", link = { title = "Help", url = "https://example.com/help" } }]

[story]
title = "A story"
paragraphs = ["First.", "Second."]
signature = "A. Person"

[closing]
title = "Write"
text = "Say hello."
contact = { label = "Write to us", email = "hi@example.com" }
"#
            .into(),
        ),
        commit: "abc1234".into(),
        ..pigeon_branding::Input::default()
    }
}

/// The pigeon.dev page's shape on the branding template (`site/`, a neutral example): the mockup's parts
/// and copy, the typed words shuffled per commit with the last word always last, the moving dots
/// as SVG, and no script
/// anywhere: every file passes the checks core applies when it serves the apex
/// (`site_publish::scriptless`), under a CSP that allows inline styles and no script.
#[test]
fn branding_template_renders_the_pigeon_dev_page() {
    use pigeon_core::site_publish::{is_script_type, scriptless};

    let out = pigeon_branding::render(&branding_site("abc1234")).expect("site/ renders");
    assert_eq!((out.template, out.version), ("branding@1", "1.1.0"));
    assert_eq!(out.digest, pigeon_branding::digest());
    assert_eq!(out.statics, ["story/placeholder.webp"]);
    assert_eq!(
        out.files.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "404.html",
            "apple-touch-icon.png",
            "assets/branding.css",
            "favicon-32.png",
            "index.html",
            "mark/head.webp"
        ]
    );
    let text = |p: &str| String::from_utf8(out.files[p].0.clone()).unwrap();
    let index = text("index.html");
    for copy in [
        "<span class=\"pmark\"><img src=\"/mark/head.webp\" alt=\"\"",
        "<span class=\"wm\">pigeon</span>",
        "<span class=\"l1\">It happened.</span><br>Proof is in the <span class=\"mbr\"></span><span class=\"slot\">",
        "<br class=\"wbr\">questions you learned not to ask",
        "<span class=\"bio2\">Take back what’s yours, starting with your timeline of what happened.</span>",
        "<span class=\"invite\">In private testing</span><span class=\"sep\" aria-hidden=\"true\">•</span>",
        "<a class=\"btn mail\" href=\"mailto:hello@pigeon.dev?subject=Learn%20more%20about%20Pigeon\">Email to learn more <span class=\"addr\">hello@pigeon.dev</span></a>",
        "<blockquote class=\"qt\">“Something feels wrong, but I can’t prove it.”</blockquote>",
        "<p class=\"famnote\"><b>Trust your instinct.</b> It’s normal to feel overwhelmed.",
        "<h2 id=\"get-h\">A clear account of what happened, with the proof attached</h2>",
        "<div class=\"out\"><span class=\"ic\">4</span><div><h3>A report you can hand over</h3>",
        "<li class=\"ev flag\"><span class=\"d\">May 2023</span>",
        "<span class=\"flagc\">9th lockout this year</span>",
        "<div class=\"t\">“I must have grabbed the wrong card.”</div>",
        "<h2 id=\"safe-h\">Before you start</h2>",
        "<li><b>Upload, don’t forward.</b> Forwards show in your sent folder.</li>",
        "<a href=\"https://www.canada.ca/en/public-health/services/health-promotion/stop-family-violence/services.html\" target=\"_blank\" rel=\"noopener\">Find family violence services in Canada",
        "<h2 id=\"how-h\">Get started in three steps</h2>",
        "<ol class=\"steps3 lite\" style=\"--n:3\">",
        "<li><span class=\"num\">3</span><h3>Ask what happened</h3>",
        "<h2 id=\"feats-h\">How pigeon helps</h2>",
        "<h3>Reads everything you have</h3>",
        "<h3>Spots the pattern</h3>",
        "<svg viewBox=\"0 0 300 96\" role=\"img\"",
        "<rect class=\"x2\"",
        ">“my family needed it”</text>",
        "<text class=\"fl note\"",
        "<h3>Private to you</h3>",
        "<section class=\"endband\">",
        "<h2 id=\"story-h\">A story goes here.</h2>",
        "<p><img class=\"storyimg\" src=\"/story/placeholder.webp\" alt=\"A placeholder silhouette on a grey background\" width=\"128\" height=\"160\">A second paragraph",
        "<div class=\"byline\">",
        "<aside class=\"closer\" aria-labelledby=\"close-h\">",
        "<h2 id=\"close-h\">If this sounds like you, I’d like to hear from you</h2>",
        "<input type=\"checkbox\" id=\"who\" class=\"who\"><label for=\"who\" class=\"copy\">",
        "<a class=\"ext\" href=\"https://",
        "\" target=\"_blank\" rel=\"noopener\">",
        "<svg class=\"pin\" aria-hidden=\"true\"",
        "<animateMotion ",
    ] {
        assert!(index.contains(copy), "{copy}");
    }
    // The typed words: each once in the slot's sizing stack, in a shuffled order that ends with
    // the last word, with one keyframes rule per word in the page's own <style>.
    let words = [
        "emails.",
        "photos.",
        "videos.",
        "voice recordings.",
        "bank statements.",
        "screenshots.",
    ];
    let order = |html: &str| -> Vec<String> {
        html.split("<em class=\"z\">")
            .skip(1)
            .map(|s| s.split("</em>").next().unwrap().to_string())
            .collect()
    };
    // The blocks come in their fixed order, whatever their order in the file.
    let at = |s: &str| index.find(s).unwrap_or_else(|| panic!("{s}"));
    let blocks = [
        "class=\"mast\"",
        "class=\"fam\"",
        "class=\"get\"",
        "class=\"safeband\"",
        "class=\"how\"",
        "class=\"feats\"",
        "class=\"endband\"",
    ];
    assert!(
        blocks.windows(2).all(|w| at(w[0]) < at(w[1])),
        "block order"
    );
    let typed = order(&index);
    assert_eq!(typed.len(), 7);
    assert_eq!(typed[6], "uncertainty.");
    let mut head = typed[..6].to_vec();
    head.sort();
    let mut want = words.map(String::from).to_vec();
    want.sort();
    assert_eq!(head, want);
    assert_eq!(index.matches("@keyframes t").count(), 7);
    assert!(index.contains("<span class=\"sr\">"));
    // Pure, and seeded by the content and the commit: the same commit renders the same bytes,
    // another reorders the words and redraws the dots, and nothing else changes.
    assert_eq!(
        pigeon_branding::render(&branding_site("abc1234")).unwrap(),
        out
    );
    let orders: std::collections::BTreeSet<Vec<String>> = ["1", "2", "3", "4", "5", "6"]
        .iter()
        .map(|c| {
            let o = pigeon_branding::render(&branding_site(c)).unwrap();
            assert_eq!(
                o.files["assets/branding.css"],
                out.files["assets/branding.css"]
            );
            order(&String::from_utf8(o.files["index.html"].0.clone()).unwrap())
        })
        .collect();
    assert!(orders.len() > 1, "the order follows the commit");
    assert!(orders.iter().all(|o| o[6] == "uncertainty."));
    // Motion is CSS and SVG, and stops when motion is reduced.
    let css = text("assets/branding.css");
    assert!(
        css.contains("@media (prefers-reduced-motion: reduce) { .mast .pin { display: none; } }")
    );
    assert!(css.contains(".head .w { animation: none !important; }"));
    assert!(index.contains("<link rel=\"stylesheet\" href=\"/assets/branding.css?v="));
    // No script, ever: core's serve-time check passes every file, the CSP the apex sends has no
    // script-src and allows what the page uses (its stylesheet, its <style>, its images), and
    // nothing is loaded from elsewhere.
    let csp = pigeon_core::home::CSP;
    assert!(csp.contains("default-src 'none'") && !csp.contains("script-src"));
    assert!(csp.contains("style-src 'self' 'unsafe-inline'") && csp.contains("img-src 'self'"));
    for (path, (bytes, kind)) in &out.files {
        assert!(!is_script_type(kind), "{path}");
        assert!(scriptless(kind, bytes), "{path} is not script-free");
        if kind.starts_with("text/") {
            let body = String::from_utf8(bytes.clone()).unwrap();
            let lower = body.to_lowercase();
            assert!(!lower.contains("<script"), "{path}");
            assert!(!lower.contains("javascript:"), "{path}");
            assert_eq!(event_handlers(&body), Vec::<String>::new(), "{path}");
            assert!(
                !lower.contains("src=\"http") && !lower.contains("url(http"),
                "{path}"
            );
            assert!(
                !lower.contains("@import") && !lower.contains("@font-face"),
                "{path}"
            );
        }
    }
    assert!(text("404.html").contains("Page not found"));
}

/// The fictional example renders each kind it names; and what `branding` refuses, with the
/// file and line: unknown keys and kinds, a picture it cannot draw, wide steps after narrow
/// ones, bad links and addresses, a missing page, uncarried majors and pins that allow
/// nothing, and static files the template generates.
#[test]
fn branding_template_problems() {
    use pigeon_branding::{Problem, render, render_pinned};

    let out = render(&branding_example()).expect("the example renders");
    let index = String::from_utf8(out.files["index.html"].0.clone()).unwrap();
    for copy in [
        "href=\"mailto:hi@example.com?subject=Hello%20there\"",
        "First part —<br class=\"wbr\">second part.",
        "<text class=\"fl\" x=\"8\" y=\"13\">one</text>",
        "<text class=\"fl o\"",
        "<span class=\"f\"><i>PDF</i>A file</span>",
        "<span><sup>1</sup>A source</span>",
        "<span class=\"t1\">© 2026 Example Co.</span><span class=\"t2\">© 2026 Example Co., a fictional company</span>",
        "<rect class=\"x1\"",
        ">a note</text>",
        "<ol class=\"steps3\" style=\"--n:3\">",
        "<li><span class=\"num\">3</span><h3>Text</h3>",
        "<blockquote class=\"qt\">“One.”</blockquote>",
        "<p class=\"famnote\"><b>Lead.</b> The note.</p>",
        "<li class=\"ev flag\"><span class=\"d\">1 Jan</span>",
        "<span class=\"flagc\">odd</span>",
        "<a href=\"https://example.com/help\" target=\"_blank\" rel=\"noopener\">Help",
        "<section class=\"endband\">",
        "<div class=\"byline\">A. Person</div>",
        "<h2 id=\"close-h\">Write</h2>",
    ] {
        assert!(index.contains(copy), "{copy}");
    }
    assert!(!index.contains("class=\"step0\""), "no wide step");
    assert!(!index.contains("storyimg"), "no photo");

    let problems = |input: &pigeon_branding::Input| -> Vec<String> {
        render(input)
            .expect_err("refused")
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    let with_index = |f: &dyn Fn(&str) -> String| {
        let mut i = branding_example();
        i.index = Some(f(i.index.as_deref().unwrap()));
        i
    };
    let one = |input: &pigeon_branding::Input, want: &str| {
        let got = problems(input);
        assert!(got.iter().any(|p| p.contains(want)), "{want}: {got:?}");
    };
    one(
        &with_index(&|s| s.replace("wordmark = ", "colour = \"red\"\nwordmark = ")),
        "content/index.toml:2: unknown field `colour`",
    );
    one(
        &with_index(&|s| s.replace("kind = \"merge\"", "kind = \"pie\"")),
        "content/index.toml:17: unknown variant `pie`",
    );
    one(
        &with_index(&|s| s.replace("sources = [\"one\", \"two\"]", "sources = []")),
        "content/index.toml:14: a merge picture has one to four `sources`",
    );
    one(
        &with_index(&|s| s.replace("ref = \"1\" }], sources", "ref = \"9\" }], sources")),
        "a report row refers to `9`, which no source names",
    );
    one(
        &with_index(&|s| s.replace("title = \"Report\"", "title = \"Report\"\nwide = true")),
        "step `2` is wide after a step that is not: put wide steps first",
    );
    one(
        &with_index(&|s| s.replace("hi@example.com", "hi@example.com?bcc=x")),
        "[hero.contact] `email`",
    );
    one(
        &with_index(&|s| s.replace("values = [1, 1, 9, 1]", "values = [1, -1]")),
        "`values` are zero or more",
    );
    one(
        &with_index(&|s| s.replace("month = 2", "month = 9")),
        "an excuse's `month` counts from one, up to the 3 `after` amounts",
    );
    one(
        &with_index(&|s| s.replace("quotes = [\"One.\", \"Two.\"]", "quotes = []")),
        "[familiar] has one to nine `quotes`",
    );
    one(
        &with_index(&|s| s.replace("https://example.com/help", "javascript:x")),
        "[before] link `Help` goes to `javascript:x`",
    );
    let photo = |src: &str| {
        with_index(&|s| {
            s.replace(
                "signature = \"A. Person\"",
                &format!("signature = \"A. Person\"\nphoto = {{ src = \"{src}\", alt = \"Me\" }}"),
            )
        })
    };
    one(
        &photo("/me.webp"),
        "[story.photo] `src` `/me.webp` is not in the repository: add static/me.webp",
    );
    one(&photo("/../me.webp"), "name an image under static/");
    let mut with_photo = photo("/me.webp");
    with_photo.statics = ["me.webp".to_string()].into();
    let shown = String::from_utf8(
        render(&with_photo).expect("renders").files["index.html"]
            .0
            .clone(),
    )
    .unwrap();
    assert!(shown.contains("<p><img class=\"storyimg\" src=\"/me.webp\" alt=\"Me\""));
    let mut bad_link = branding_example();
    bad_link.site_toml = bad_link
        .site_toml
        .replace("https://example.com", "javascript:alert(1)");
    one(
        &bad_link,
        ".pigeon/site.toml: [footer] link `example.com` goes to `javascript:alert(1)`",
    );
    let mut extra = branding_example();
    extra.site_toml.push_str("theme = \"dark\"\n");
    one(&extra, ".pigeon/site.toml:");
    let mut none = branding_example();
    none.index = None;
    assert_eq!(
        render(&none).unwrap_err(),
        [Problem {
            file: "content/index.toml".into(),
            line: None,
            message: "the page is missing: add content/index.toml".into(),
        }]
    );
    let mut landing = branding_example();
    landing.site_toml = landing.site_toml.replace("branding@1", "landing@1");
    one(&landing, "is not a branding template; name branding@1");
    let mut two = branding_example();
    two.site_toml = two.site_toml.replace("branding@1", "branding@2");
    one(&two, "this pigeon carries no branding@2");
    let got: Vec<String> = render_pinned(&branding_example(), &|v| v == "0.9.0")
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(got[0].contains("carries branding@1 versions 1.1.0; the instance's pin allows none"));
    let mut clash = branding_example();
    clash.statics = ["index.html".to_string(), "robots.txt".to_string()].into();
    one(
        &clash,
        "static/index.html: /index.html is generated by branding@1",
    );

    // pigeon-sites dispatches `branding@…` to it, from a repository's files, with its pin and
    // the line leading the message.
    use crate::sites_templates::{Parts, Template, render as dispatch, split};
    assert_eq!(
        Template::of("template = \"branding@1\"\n"),
        Template::Branding
    );
    assert_eq!(Template::Branding.component(), "branding");
    let ex = branding_example();
    let s = split(vec![
        (
            ".pigeon/site.toml".into(),
            ex.site_toml.clone().into_bytes(),
        ),
        (
            "content/index.toml".into(),
            ex.index.clone().unwrap().into_bytes(),
        ),
        ("content/pages/a.md".into(), b"ignored".to_vec()),
        ("static/robots.txt".into(), b"User-agent: *\n".to_vec()),
    ])
    .unwrap();
    let parts = Parts {
        commit: "abc1234".into(),
        ..s.parts
    };
    let got = dispatch(&parts, &|t, v| t == Template::Branding && v == "1.1.0").unwrap();
    assert_eq!((got.kind, got.template), (Template::Branding, "branding@1"));
    assert_eq!(got.renderer_digest, pigeon_branding::renderer_digest());
    assert_eq!(got.statics, ["robots.txt"]);
    let refused = dispatch(
        &Parts {
            index: Some(
                ex.index
                    .clone()
                    .unwrap()
                    .replace("wordmark = ", "x = 1\nwordmark = "),
            ),
            ..parts.clone()
        },
        &|_, _| true,
    )
    .unwrap_err();
    assert!(
        refused[0]
            .to_string()
            .starts_with("content/index.toml: line 2: unknown field `x`"),
        "{refused:?}"
    );
}

/// `branding@1`'s digest covers its stylesheet and images, and is tied to its version here: a
/// change to either is a new template version with a changelog line, then a new digest below.
#[test]
fn branding_template_digest_tied_to_version() {
    use pigeon_core::versions::{Component, Entry, Kind};

    let pinned = [(
        "1.1.0",
        "050bd58e7dbb2c7c0be9f9cbd3ba0a587842db628397a4aa026ed237e291a6eb",
    )];
    assert_eq!(pigeon_branding::TEMPLATES.len(), pinned.len());
    for (t, (version, digest)) in pigeon_branding::TEMPLATES.iter().zip(pinned) {
        assert_eq!(t.version, version);
        assert_eq!(
            pigeon_branding::template_digest(t),
            digest,
            "branding@{} {version} changed its stylesheet or images: add a version and a \
             CHANGELOG line in src/branding/src/lib.rs, then pin its digest here",
            t.major
        );
    }
    assert_ne!(
        pigeon_branding::renderer_digest(),
        pigeon_landing::renderer_digest()
    );
    let serves: Vec<&str> = pigeon_branding::TEMPLATES
        .iter()
        .map(|t| t.version)
        .collect();
    let mut c = Component::new("branding", Kind::Template, serves[0]).serving(&serves);
    c.changelog = pigeon_branding::CHANGELOG
        .iter()
        .map(|e| Entry {
            version: e.version.into(),
            breaking: e.breaking,
            summary: e.summary.into(),
            migration: e.migration.map(str::to_string),
        })
        .collect();
    assert_eq!(c.problems(), Vec::<String>::new());
    assert_eq!(c.version.to_string(), pigeon_branding::VERSION);
}

/// sha256 of `bytes`, in hex.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `branding@1` is deprecated in favour of `fly@1`, and renders exactly as it did before `fly@1`
/// came: the fictional example's pages at one commit are the bytes pinned here (taken from the
/// renderer before `fly` was added), and it still draws calm walks beside the doubtful ones.
#[test]
fn branding_template_output_unchanged_by_fly() {
    let out = pigeon_branding::render(&branding_example()).expect("the example renders");
    assert_eq!((out.template, out.version), ("branding@1", "1.1.0"));
    for (path, digest) in [
        (
            "index.html",
            "ec8c0da30ae16b0aceeb44dd1faf453afebbf2b66b21c0dd6032fdb2fd64d9b1",
        ),
        (
            "404.html",
            "d4eae05b898f0a57939a979f88b0c52d8881e2cc3f5be1f9e17c12b3c2fd2c6e",
        ),
        (
            "assets/branding.css",
            "8071199ebcdbaae909bba559f842792d2252cec9c1ff61464738fd3355356a99",
        ),
    ] {
        assert_eq!(
            sha256_hex(&out.files[path].0),
            digest,
            "branding@1's {path} changed; branding@1 is deprecated and must render as it did"
        );
    }
    let index = String::from_utf8(out.files["index.html"].0.clone()).unwrap();
    assert_eq!(index.matches("<g class=\"walk calm\">").count(), 3);
    assert_eq!(index.matches("<g class=\"walk doubt\">").count(), 3);
    assert!(
        pigeon_branding::CHANGELOG
            .iter()
            .all(|c| c.version != "1.2.0")
    );
    assert!(
        pigeon_branding::FLY_CHANGELOG
            .iter()
            .any(|c| c.summary.contains("branding@1 is deprecated"))
    );
}

/// The hero's walks as `(head path, opacity keyTimes)`, in order, for `class` (`calm` or
/// `doubt`), and the cycle's length in ms.
fn hero_walks(index: &str, class: &str) -> (Vec<(String, Vec<f64>)>, f64) {
    let mut walks = Vec::new();
    let mut dur = 0.0;
    for g in index.split(&format!("<g class=\"head {class}\"")).skip(1) {
        let g = g.split("</g>").next().unwrap();
        let attr = |s: &str, name: &str| -> String {
            s.split(&format!("{name}=\""))
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap()
                .to_string()
        };
        let motion = g.split("<animateMotion").nth(1).unwrap();
        let opacity = g.split("attributeName=\"opacity\"").nth(1).unwrap();
        dur = attr(motion, "dur").trim_end_matches("ms").parse().unwrap();
        let times = attr(opacity, "keyTimes")
            .split(';')
            .map(|t| t.parse::<f64>().unwrap())
            .collect();
        walks.push((attr(motion, "path"), times));
    }
    (walks, dur)
}

/// `fly@1` renders the same content as `branding@1`, with one difference in the hero: no calm
/// walks, only the doubtful (wandering) ones from the same seed, filled with the accent, back to
/// back: the first about a second after load, each next one about a second after the one
/// before leaves. Everything else on the page is `branding@1`'s, and there is no script.
#[test]
fn fly_template_renders_only_wandering_walks_in_the_accent() {
    use pigeon_core::site_publish::scriptless;

    let as_fly = |mut i: pigeon_branding::Input| {
        i.site_toml = i
            .site_toml
            .replace("template = \"branding@1\"", "template = \"fly@1\"");
        assert!(i.site_toml.contains("template = \"fly@1\""));
        i
    };
    for (branding_in, fly_in) in [
        (branding_site("abc1234"), as_fly(branding_site("abc1234"))),
        (branding_example(), as_fly(branding_example())),
    ] {
        let b = pigeon_branding::render(&branding_in).unwrap();
        let f = pigeon_branding::render(&fly_in).expect("fly@1 renders branding@1's content");
        assert_eq!((f.template, f.version), ("fly@1", "1.2.0"));
        assert_eq!(f.digest, pigeon_branding::fly_digest());
        assert_ne!(f.digest, b.digest);
        assert_eq!(
            f.files.keys().collect::<Vec<_>>(),
            b.files.keys().collect::<Vec<_>>()
        );
        let text =
            |o: &pigeon_branding::Output, p: &str| String::from_utf8(o.files[p].0.clone()).unwrap();
        let (bi, fi) = (text(&b, "index.html"), text(&f, "index.html"));
        // No calm walk, pattern or head; the three doubtful walks, the same paths as
        // branding@1's at this seed.
        for calm in ["class=\"calm\"", "walk calm", "head calm", "bd-pa"] {
            assert!(!fi.contains(calm), "{calm}");
            assert!(bi.contains(calm), "{calm}");
        }
        let (fw, dur) = hero_walks(&fi, "doubt");
        let (bw, _) = hero_walks(&bi, "doubt");
        assert_eq!(fw.len(), 3);
        assert_eq!(
            fw.iter().map(|w| &w.0).collect::<Vec<_>>(),
            bw.iter().map(|w| &w.0).collect::<Vec<_>>()
        );
        // Timing: the first head appears about 1s after load; each next one about 1s after the
        // head before it leaves.
        let ms = |k: f64| k * dur;
        assert!((ms(fw[0].1[1]) - 1000.0).abs() < 5.0, "{}", ms(fw[0].1[1]));
        for w in fw.windows(2) {
            let pause = ms(w[1].1[1]) - ms(w[0].1[3]);
            assert!((pause - 1000.0).abs() < 5.0, "{pause}");
        }
        // Pink: the stylesheet is branding@1's, then the accent on the doubtful dots, side
        // strands and heads.
        let (bc, fc) = (
            text(&b, "assets/branding.css"),
            text(&f, "assets/branding.css"),
        );
        assert!(fc.starts_with(&bc));
        assert!(
            fc[bc.len()..].contains(".pin .doubt, .pin .side { fill: var(--accent); }"),
            "{}",
            &fc[bc.len()..]
        );
        assert_eq!(fc, pigeon_branding::FLY_CSS);
        // Everything outside the hero's dots (and the stylesheet's cache-buster) is the same.
        let unbust = |html: &str| -> String {
            let (a, rest) = html.split_once("branding.css?v=").unwrap();
            format!("{a}{}", rest.split_once('"').unwrap().1)
        };
        let undot = |html: &str| -> String {
            let (a, rest) = html.split_once("<svg class=\"pin\"").unwrap();
            format!("{a}{}", rest.split_once("</svg>").unwrap().1)
        };
        assert_eq!(unbust(&undot(&fi)), unbust(&undot(&bi)));
        assert_eq!(unbust(&text(&f, "404.html")), unbust(&text(&b, "404.html")));
        // No script, ever.
        for (path, (bytes, kind)) in &f.files {
            assert!(scriptless(kind, bytes), "{path} is not script-free");
            if kind.starts_with("text/") {
                let body = String::from_utf8(bytes.clone()).unwrap();
                assert!(!body.to_lowercase().contains("<script"), "{path}");
                assert_eq!(event_handlers(&body), Vec::<String>::new(), "{path}");
            }
        }
        assert_eq!(pigeon_branding::render(&fly_in).unwrap(), f, "pure");
    }
}

/// `fly@1` 1.1.0's `[hero] wordmark_accent`: text drawn right after the wordmark, inside the same
/// `.wm` element, in the accent, escaped. Absent or empty, the wordmark is drawn as before (and
/// with the field absent the page is `branding@1`'s outside the dots, as
/// `fly_template_renders_only_wandering_walks_in_the_accent` checks). Any change to
/// `content/index.toml` reseeds the page, so only the wordmark's element is compared across
/// texts. `branding@1` refuses the field, so its page never changes.
#[test]
fn fly_template_wordmark_accent() {
    let fly = |index: &dyn Fn(&str) -> String| {
        let mut i = branding_example();
        i.site_toml = i.site_toml.replace("branding@1", "fly@1");
        i.index = i.index.map(|t| index(&t));
        i
    };
    let with = |accent: &'static str| {
        move |t: &str| {
            t.replace(
                "wordmark = ",
                &format!("wordmark_accent = {accent}\nwordmark = "),
            )
        }
    };
    let brandrow = |html: &str| -> String {
        let (_, rest) = html.split_once("<div class=\"brandrow\">").unwrap();
        rest.split_once("</div>").unwrap().0.to_string()
    };
    let html = |i: &pigeon_branding::Input| -> String {
        let out = pigeon_branding::render(i).expect("renders");
        assert_eq!((out.template, out.version), ("fly@1", "1.2.0"));
        String::from_utf8(out.files["index.html"].0.clone()).unwrap()
    };
    // Absent or empty: no accent span; the wordmark element as it was, and the same page.
    let plain = html(&fly(&|t| t.to_string()));
    assert!(plain.contains("<span class=\"wm\">example</span></div>"));
    assert!(!plain.contains("wm-accent"));
    for empty in ["\"\"", "\"  \""] {
        let e = html(&fly(&with(empty)));
        assert_eq!(brandrow(&e), brandrow(&plain));
        assert!(!e.contains("wm-accent"));
    }

    // Set: the ending in its own span inside `.wm`, escaped; nothing else on the page moves.
    let set = html(&fly(&with("\".test\"")));
    assert!(
        set.contains(
            "<span class=\"wm\">example<span class=\"wm-accent\">.test</span></span></div>"
        ),
        "{set}"
    );
    assert_eq!(
        brandrow(&set).replace("<span class=\"wm-accent\">.test</span>", ""),
        brandrow(&plain)
    );
    assert_eq!(set.matches("wm-accent").count(), 1);
    let hostile = html(&fly(&with(r#"'<b onclick="x">&'"#)));
    assert!(
        hostile.contains("<span class=\"wm-accent\">&lt;b onclick=&quot;x&quot;&gt;&amp;</span>")
    );
    assert!(!hostile.contains("<b onclick"));
    assert!(pigeon_core::site_publish::scriptless(
        "text/html; charset=utf-8",
        hostile.as_bytes()
    ));
    // The accent's colour is in fly@1's stylesheet only.
    assert!(
        pigeon_branding::FLY_CSS.contains(".brandrow .wm .wm-accent { color: var(--accent); }")
    );
    assert!(!pigeon_branding::CSS.contains("wm-accent"));

    // branding@1 refuses it, with its line, and renders as before without it.
    let mut b = branding_example();
    b.index = b.index.map(|t| with("\".test\"")(&t));
    let line = b
        .index
        .as_deref()
        .unwrap()
        .lines()
        .position(|l| l.starts_with("wordmark_accent"))
        .unwrap()
        + 1;
    let refused: Vec<String> = pigeon_branding::render(&b)
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        refused,
        [format!(
            "content/index.toml:{line}: [hero] `wordmark_accent` is drawn only by fly@1: name fly@1 in `template`, or remove it"
        )]
    );
    let mut empty = branding_example();
    empty.index = empty.index.map(|t| with("\"\"")(&t));
    let a = pigeon_branding::render(&empty).expect("an empty accent is no accent");
    let base = pigeon_branding::render(&branding_example()).unwrap();
    let text =
        |o: &pigeon_branding::Output| String::from_utf8(o.files["index.html"].0.clone()).unwrap();
    assert_eq!(brandrow(&text(&a)), brandrow(&text(&base)));
    assert!(!text(&a).contains("wm-accent"));
    assert_eq!(
        a.files["assets/branding.css"],
        base.files["assets/branding.css"]
    );
    assert_eq!(a.digest, base.digest);
}

/// `fly@1` 1.2.0's `[closing] note`: a short line drawn after the closing's email button, in one
/// row with it, past an `aria-hidden` `•`, escaped. Absent or blank, the closing is drawn exactly
/// as in 1.1.0. The row's layout (the note on its own line, the `•` hidden, when narrow) is a
/// container query in fly@1's stylesheet only. `branding@1` refuses the field, with its line (the
/// example's `[familiar]` has a `note` of its own, earlier), so its page never changes.
#[test]
fn fly_template_closing_note() {
    let with = |note: &'static str| {
        move |t: &str| {
            t.replace(
                "text = \"Say hello.\"
",
                &format!(
                    "text = \"Say hello.\"
note = {note}
"
                ),
            )
        }
    };
    let fly = |index: &dyn Fn(&str) -> String| {
        let mut i = branding_example();
        i.site_toml = i.site_toml.replace("branding@1", "fly@1");
        i.index = i.index.map(|t| index(&t));
        i
    };
    let closer = |html: &str| -> String {
        let (_, rest) = html.split_once("<aside class=\"closer\"").unwrap();
        rest.split_once("</aside>").unwrap().0.to_string()
    };
    let html = |i: &pigeon_branding::Input| -> String {
        let out = pigeon_branding::render(i).expect("renders");
        assert_eq!((out.template, out.version), ("fly@1", "1.2.0"));
        String::from_utf8(out.files["index.html"].0.clone()).unwrap()
    };
    let button = "<a class=\"btn mail\" href=\"mailto:hi@example.com\">Write to us <span class=\"addr\">hi@example.com</span></a>";

    // Absent, empty or blank: the closing as in 1.1.0, the button straight after the text.
    let plain = html(&fly(&|t| t.to_string()));
    assert!(
        plain.contains(&format!("<p>Say hello.</p></div>{button}</div></aside>")),
        "{plain}"
    );
    assert!(!plain.contains("mailrow") && !plain.contains("mailnote"));
    for empty in ["\"\"", "\"   \""] {
        let e = html(&fly(&with(empty)));
        assert_eq!(closer(&e), closer(&plain));
        assert!(!e.contains("mailrow"));
    }

    // Set: the button, the separator, then the note, in one row; escaped.
    let set = html(&fly(&with("\"Usually answered within a day.\"")));
    assert!(
        set.contains(&format!(
            "<p>Say hello.</p></div><div class=\"mailrow\">{button}<span class=\"mailsep\" aria-hidden=\"true\">•</span><span class=\"mailnote\">Usually answered within a day.</span></div></div></aside>"
        )),
        "{set}"
    );
    assert_eq!(set.matches("mailnote").count(), 1);
    assert_eq!(set.matches("•").count(), plain.matches("•").count() + 1);
    let hostile = html(&fly(&with(r#"'<b onclick="x">&'"#)));
    assert!(
        hostile.contains("<span class=\"mailnote\">&lt;b onclick=&quot;x&quot;&gt;&amp;</span>")
    );
    assert!(!hostile.contains("<b onclick"));
    assert!(pigeon_core::site_publish::scriptless(
        "text/html; charset=utf-8",
        hostile.as_bytes()
    ));

    // The row's rules are in fly@1's stylesheet only.
    for rule in [
        ".closer .mailrow { container-type: inline-size; width: 100%; display: flex; flex-wrap: wrap; align-items: center; gap: 6px 8px; }",
        ".closer .mailsep, .closer .mailnote { color: var(--muted);",
        "@container (max-width: 460px) { .closer .mailsep { display: none; } .closer .mailnote { flex-basis: 100%; } }",
    ] {
        assert!(pigeon_branding::FLY_CSS.contains(rule), "{rule}");
    }
    assert!(
        !pigeon_branding::CSS.contains("mailrow") && !pigeon_branding::CSS.contains("mailnote")
    );

    // branding@1 refuses it, with its line (not `[familiar]`'s `note`); an empty one is ignored.
    let mut b = branding_example();
    b.index = b.index.map(|t| with("\"Soon.\"")(&t));
    let line = b
        .index
        .as_deref()
        .unwrap()
        .lines()
        .position(|l| l == "note = \"Soon.\"")
        .unwrap()
        + 1;
    let refused: Vec<String> = pigeon_branding::render(&b)
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        refused,
        [format!(
            "content/index.toml:{line}: [closing] `note` is drawn only by fly@1: name fly@1 in `template`, or remove it"
        )]
    );
    let mut empty = branding_example();
    empty.index = empty.index.map(|t| with("\"\"")(&t));
    let a = pigeon_branding::render(&empty).expect("an empty note is no note");
    let base = pigeon_branding::render(&branding_example()).unwrap();
    let text =
        |o: &pigeon_branding::Output| String::from_utf8(o.files["index.html"].0.clone()).unwrap();
    assert_eq!(closer(&text(&a)), closer(&text(&base)));
    assert!(!text(&a).contains("mailrow"));
    assert_eq!(
        a.files["assets/branding.css"],
        base.files["assets/branding.css"]
    );
    assert_eq!(a.digest, base.digest);
}

/// `fly@1`'s own problems, digest, version and changelog; pigeon-sites dispatches `fly@…` to it
/// with its own pin (`fly`), and the home instance's apex still publishes only `landing@1` or
/// `branding@1`.
#[test]
fn fly_template_dispatched_versioned_and_pinned() {
    use crate::sites_templates::{Parts, Template, home_release, render as dispatch, split};
    use pigeon_branding::render_pinned;
    use pigeon_core::versions::{Component, Entry, Kind};

    let mut ex = branding_example();
    ex.site_toml = ex.site_toml.replace("branding@1", "fly@1");
    let problems = |i: &pigeon_branding::Input, allows: &dyn Fn(&str) -> bool| -> Vec<String> {
        render_pinned(i, allows)
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    let mut two = ex.clone();
    two.site_toml = two.site_toml.replace("fly@1", "fly@2");
    assert_eq!(
        problems(&two, &|_| true),
        [".pigeon/site.toml: this pigeon carries no fly@2; name fly@1 in `template`"]
    );
    assert!(
        problems(&ex, &|v| v == "1.1.0")[0]
            .contains("carries fly@1 versions 1.2.0; the instance's pin allows none")
    );
    let mut bad = ex.clone();
    bad.site_toml = bad.site_toml.replace("fly@1", "flying@1");
    assert!(
        problems(&bad, &|_| true)[0]
            .contains("is not a branding template; name branding@1 or fly@1")
    );
    let mut clash = ex.clone();
    clash.statics = ["index.html".to_string()].into();
    assert!(problems(&clash, &|_| true)[0].contains("/index.html is generated by fly@1"));

    // Its digest, tied to its version; its own component, which keeps the rules.
    let pinned = [(
        "1.2.0",
        "dcdb4ada172de72e0a0b62095071ae22b31ec96ff3454c92a310bfbcba542b6f",
    )];
    assert_eq!(pigeon_branding::FLY_TEMPLATES.len(), pinned.len());
    for (t, (version, digest)) in pigeon_branding::FLY_TEMPLATES.iter().zip(pinned) {
        assert_eq!(
            (t.name, t.family, t.version),
            ("fly@1", pigeon_branding::Family::Fly, version)
        );
        assert_eq!(
            pigeon_branding::template_digest(t),
            digest,
            "fly@{} {version} changed its stylesheet or images: add a version and a \
             FLY_CHANGELOG line in src/branding/src/lib.rs, then pin its digest here",
            t.major
        );
    }
    assert_eq!(pigeon_branding::fly_digest(), pinned[0].1);
    let serves: Vec<&str> = pigeon_branding::FLY_TEMPLATES
        .iter()
        .map(|t| t.version)
        .collect();
    let mut c = Component::new("fly", Kind::Template, serves[0]).serving(&serves);
    c.changelog = pigeon_branding::FLY_CHANGELOG
        .iter()
        .map(|e| Entry {
            version: e.version.into(),
            breaking: e.breaking,
            summary: e.summary.into(),
            migration: e.migration.map(str::to_string),
        })
        .collect();
    assert_eq!(c.problems(), Vec::<String>::new());
    assert_eq!(c.version.to_string(), pigeon_branding::FLY_VERSION);
    assert_eq!(pigeon_branding::FLY_TEMPLATE, "fly@1");

    // Dispatch: `fly@…` is its own template, with its own pin key, rendered by the branding
    // crate; `branding@…` is still branding.
    assert_eq!(Template::of("template = \"fly@1\"\n"), Template::Fly);
    assert_eq!(
        Template::of("template = \"branding@1\"\n"),
        Template::Branding
    );
    assert_eq!(Template::Fly.component(), "fly");
    assert_eq!(
        Template::Fly.renderer_digest(),
        pigeon_branding::renderer_digest()
    );
    let files = vec![
        (
            ".pigeon/site.toml".to_string(),
            ex.site_toml.clone().into_bytes(),
        ),
        (
            "content/index.toml".to_string(),
            ex.index.clone().unwrap().into_bytes(),
        ),
        ("static/robots.txt".to_string(), b"User-agent: *\n".to_vec()),
    ];
    let s = split(files.clone()).unwrap();
    assert!(s.has_site_toml);
    let parts = Parts {
        commit: "abc1234".into(),
        ..s.parts
    };
    let got = dispatch(&parts, &|t, v| t == Template::Fly && v == "1.2.0").unwrap();
    assert_eq!(
        (got.kind, got.template, got.version),
        (Template::Fly, "fly@1", "1.2.0")
    );
    assert_eq!(got.digest, pigeon_branding::fly_digest());
    assert_eq!(got.statics, ["robots.txt"]);
    // The `fly` pin is the one that counts: one on `branding` does not select fly.
    assert!(dispatch(&parts, &|t, _| t == Template::Branding).is_err());
    // Home publishing is unchanged: only landing@1 or branding@1.
    let refused = home_release(files, "abc1234", None, &|_| true).unwrap_err();
    assert!(
        refused[0].contains("only landing@1 or branding@1 is published here"),
        "{refused:?}"
    );
}

/// pigeon-sites dispatches on `site.toml`'s `template` prefix: `landing@…` to the landing
/// renderer, everything else to the blog exactly as before, with each template's own pin and
/// renderer digest.
#[test]
fn sites_template_dispatch() {
    use crate::sites_templates::{Parts, Template, render, split};

    assert_eq!(
        Template::of("template = \"landing@1\"\n"),
        Template::Landing
    );
    assert_eq!(
        Template::of("template = \"landing@7\"\n"),
        Template::Landing
    );
    for other in [
        "template = \"blog@1\"\n",
        "",
        "not toml [",
        "template = 3\n",
    ] {
        assert_eq!(Template::of(other), Template::Blog, "{other}");
    }
    assert_eq!(
        (Template::Blog.component(), Template::Landing.component()),
        ("blog", "landing")
    );
    assert_eq!(
        Template::Blog.renderer_digest(),
        pigeon_blog::renderer_digest()
    );
    assert_eq!(
        Template::Landing.renderer_digest(),
        pigeon_landing::renderer_digest()
    );

    // A blog renders byte for byte as the blog renderer alone renders it, problems included.
    let blog = pigeon_blog::Input {
        site_toml:
            "template = \"blog@1\"\n\n[site]\ntitle = \"Example\"\ndescription = \"Notes.\"\n"
                .into(),
        posts: vec![(
            "2025-01-02-a.md".into(),
            "+++\ntitle = \"A\"\ndate = 2025-01-02\n+++\nHello.\n".into(),
        )],
        statics: ["apple-touch-icon", "favicon-16x16", "favicon-32x32"]
            .iter()
            .map(|f| format!("assets/images/site/{f}.png"))
            .collect(),
        base_url: "https://example.com".into(),
        commit: "abc1234".into(),
        commit_year: 2025,
        ..pigeon_blog::Input::default()
    };
    let parts = Parts {
        site_toml: blog.site_toml.clone(),
        posts: blog.posts.clone(),
        statics: blog.statics.clone(),
        base_url: blog.base_url.clone(),
        commit: blog.commit.clone(),
        commit_year: blog.commit_year,
        ..Parts::default()
    };
    let direct = pigeon_blog::render(&blog).expect("renders");
    let via = render(&parts, &|_, _| true).expect("renders");
    assert_eq!(via.kind, Template::Blog);
    assert_eq!(via.files, direct.files);
    assert_eq!(
        (via.template, via.version),
        (direct.template, direct.version)
    );
    assert_eq!(via.digest, direct.digest);
    assert_eq!(via.renderer_digest, pigeon_blog::renderer_digest());
    let broken = Parts {
        site_toml: "template = \"blog@1\"\n".into(),
        ..parts.clone()
    };
    let want: Vec<String> = pigeon_blog::render(&pigeon_blog::Input {
        site_toml: broken.site_toml.clone(),
        ..blog.clone()
    })
    .expect_err("no [site]")
    .iter()
    .map(ToString::to_string)
    .collect();
    let got: Vec<String> = render(&broken, &|_, _| true)
        .expect_err("no [site]")
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(got, want);

    // The landing, from a repository's files, under the landing pin.
    let site = landing_site();
    let files = vec![
        (
            ".pigeon/site.toml".to_string(),
            site.site_toml.clone().into_bytes(),
        ),
        (
            "content/index.toml".to_string(),
            site.index.clone().unwrap().into_bytes(),
        ),
        (
            "content/posts/2025-01-02-a.md".to_string(),
            b"ignored".to_vec(),
        ),
        ("static/robots.txt".to_string(), b"User-agent: *\n".to_vec()),
        ("README.md".to_string(), vec![0xff]),
    ];
    let s = split(files).expect("sorted");
    assert!(s.has_site_toml);
    assert!(s.parts.posts.is_empty() && s.parts.index.is_some());
    assert_eq!(
        s.statics,
        [("robots.txt".to_string(), b"User-agent: *\n".to_vec())]
    );
    let parts = Parts {
        commit: "abc1234".into(),
        ..s.parts
    };
    let landing_only = |t: Template, v: &str| t == Template::Landing && v == "1.1.0";
    let out = render(&parts, &landing_only).expect("renders");
    assert_eq!((out.kind, out.template), (Template::Landing, "landing@1"));
    assert_eq!(out.renderer_digest, pigeon_landing::renderer_digest());
    assert_eq!(out.statics, ["robots.txt"]);
    let alone = pigeon_landing::render(&pigeon_landing::Input {
        statics: ["robots.txt".to_string()].into(),
        ..landing_site()
    })
    .expect("renders");
    assert_eq!(out.files, alone.files);
    let problems =
        render(&parts, &|t, _| t == Template::Blog).expect_err("the landing pin allows none");
    assert!(
        problems[0]
            .to_string()
            .starts_with(".pigeon/site.toml: this pigeon carries landing@1 versions 1.1.0"),
        "{problems:?}"
    );
    // A repository with no site.toml is the blog's, as before; only the chosen template's files
    // must be text.
    let none = split(vec![("content/pages/a.md".into(), b"x".to_vec())]).unwrap();
    assert!(!none.has_site_toml);
    assert!(split(vec![("content/index.toml".into(), vec![0xff])]).is_ok());
    assert!(
        split(vec![
            (
                ".pigeon/site.toml".into(),
                b"template = \"landing@1\"".to_vec()
            ),
            ("content/index.toml".into(), vec![0xff]),
        ])
        .is_err()
    );
}

/// Core (instance apply) and pigeon-sites derive a protected site's origin key from the same
/// secret, `SITE_KEY`, and no other (docs/plans/caller-keys.md, step 4): both bind it under one
/// name, both read it through `secrets_store::site_key`, and the derivations are pinned, so the
/// key core puts in the origin Worker is the one sites sends. Sites' visitor session keys come
/// from the same secret.
#[test]
fn sites_and_core_derive_protected_site_keys_from_site_key() {
    use pigeon_core::site_auth::{SITE_KEY, origin_key, session_key};

    assert_eq!(SITE_KEY, "SITE_KEY");
    let secrets = |file: &str| -> Vec<(String, String)> {
        let parsed: toml::Value = file.parse().unwrap();
        parsed["secrets_store_secrets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["binding"].as_str().unwrap().to_string(),
                    s["secret_name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let site_key = (SITE_KEY.to_string(), SITE_KEY.to_string());
    // Core and sites bind it, under its own name.
    for (worker, file) in [
        (
            "pigeon-platform",
            include_str!("../../src/platform/wrangler.toml"),
        ),
        (
            "pigeon-sites",
            include_str!("../../src/sites/wrangler.toml"),
        ),
    ] {
        assert!(secrets(file).contains(&site_key), "{worker} binds SITE_KEY");
    }
    // No other Worker does.
    for (worker, file) in [
        (
            "pigeon-model-gateway",
            include_str!("../../src/model-gateway/wrangler.toml"),
        ),
        (
            "pigeon-ci-gateway",
            include_str!("../../src/ci-gateway/wrangler.toml"),
        ),
        (
            "pigeon-ai-agents",
            include_str!("../../src/ai-agents-worker/wrangler.toml"),
        ),
        (
            "pigeon-cloud-gateway",
            include_str!("../../src/cloud-gateway/wrangler.toml"),
        ),
        (
            "pigeon-proxy",
            include_str!("../../src/proxy/wrangler.toml"),
        ),
    ] {
        assert!(
            secrets(file).iter().all(|(_, s)| s != SITE_KEY),
            "{worker} binds no SITE_KEY"
        );
    }
    // Both sides read the key the one way, and derive with the one function. Sites builds for
    // wasm only, so its source is checked rather than linked.
    let core = include_str!("../../src/capabilities/src/instances.rs");
    let sites = include_str!("../../src/sites/src/lib.rs");
    let public = include_str!("../../src/sites/src/public.rs");
    assert!(core.contains("pigeon_core::secrets_store::site_key(cx.env)"));
    assert!(core.contains("pigeon_core::site_auth::origin_key("));
    assert!(!core.contains("caller_key(cx.env)"));
    assert!(sites.contains("pigeon_core::secrets_store::site_key(env)"));
    assert!(public.contains("site_auth::origin_key(") && public.contains("keys.site"));
    assert!(public.contains("site_auth::session_key(&keys.site, scope)"));

    // The derivations, pinned (HMAC-SHA256 under the site key).
    let key = b"site key fixture";
    let upstream = "https://fixture.sandbox.workers.dev";
    assert_eq!(
        origin_key(key, "fixture", "preview", "fixture-site", upstream),
        "cb4b36e7e1466fab93fb6735dfebc176e367db120983b55ac2ee816030d80094"
    );
    assert_eq!(
        pigeon_core::sign::hex(&session_key(key, "scope")),
        "b056f8e44afcd199003503c451906f9b00b46dd3241e9add4d58af59064da8e0"
    );
    // A different secret (the retired CALLER_KEY) derives different keys: an origin Worker
    // uploaded before step 4 must be re-applied, and every visitor signs in again.
    assert_ne!(
        origin_key(
            b"caller key",
            "fixture",
            "preview",
            "fixture-site",
            upstream
        ),
        origin_key(key, "fixture", "preview", "fixture-site", upstream)
    );
}

// ---- the timeline (src/timeline, docs/plans/timeline.md) ----

/// A fictional car's history as `content/timeline.toml`: service visits (fixed), trips (on), its
/// keepers as groups (fixed) with a loan inside one, and the garages it was kept in (off), drawn
/// inside the keepers' column. One keeper's month is hidden and part of a name redacted.
const TIMELINE_TOML: &str = r#"# The Example Motors Wren, from new. Fictional.

[[track]]
id = "service"
label = "Service"
kind = "events"
colour = "green"
toggle = "fixed"

  [[track.event]]
  title = "Timing belt and water pump"
  date = "2024-05-14"
  href = "/notes/timing-belt"

  [[track.event]]
  title = "MOT passed"
  date = "2024-05-02"

  [[track.event]]
  title = "Bodywork after a hailstorm"
  date = "2018-07-09"
  hide_month = true

  [[track.event]]
  title = "Recall: seat-belt latch"
  date = "2019"

  [[track.event]]
  title = "First service"
  date = "2017-04-03"

[[track]]
id = "trips"
label = "Trips"
kind = "events"
colour = "orange"
toggle = "on"

  [[track.event]]
  title = "Coast road, 900 miles"
  date = "2021-08-20"

  [[track.event]]
  title = "Ferry to the islands"
  date = "2024-05-20"

[[track]]
id = "keepers"
label = "Keepers"
kind = "groups"
colour = "pink"
toggle = "fixed"

  [[track.group]]
  label = "Robin Sample"
  from = "2020-03"
  gap_label = "Driven by the keeper"

    [[track.group.span]]
    label = "Lent to Sam Placeholder"
    from = "2022-06"
    to = "2023-02"

  [[track.group]]
  label = "Quillon Doe"
  from = "2016-11"
  to = "2020-03"
  hide_month = true
  redact = "Quillon"

[[track]]
id = "garages"
label = "Garages"
kind = "spans"
colour = "blue"
toggle = "off"
inside = "keepers"

  [[track.span]]
  label = "Mill Lane lock-up"
  sublabel = "Exampleton"
  from = "2016-11"
  to = "2021-01"

  [[track.span]]
  label = "Harbour car park"
  from = "2021-01"
"#;

/// The `timeline@1` site around [`TIMELINE_TOML`].
fn timeline_site() -> pigeon_timeline::Input {
    pigeon_timeline::Input {
        site_toml: "template = \"timeline@1\"\n\n[site]\ntitle = \"The Wren\"\ndescription = \"A car's life.\"\nintro = \"Every keeper, garage and service.\"\n\n[[links]]\ntitle = \"Source\"\nlink = \"https://example.org/wren\"\n".into(),
        timeline: Some(TIMELINE_TOML.into()),
        base_url: "https://wren.example.org/".into(),
        commit: "abc1234".into(),
        ..pigeon_timeline::Input::default()
    }
}

/// The marker row of the spine (`tl-year` or `tl-month`) that `needle` is in, as written.
fn timeline_row<'a>(html: &'a str, needle: &str) -> &'a str {
    let at = html.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let start = html[..at]
        .rfind("<div class=\"tl-month")
        .expect("a month row");
    let end = start + html[start..].find("</div>").unwrap();
    &html[start..end]
}

/// The timeline's data file and its rows: every year from the earliest date to the latest, a
/// month only where something starts or happens, dots coloured by the shown tracks in them (ink
/// for more than one), fixed tracks as labels and the others as switches, hidden months, and
/// redactions that leave no trace in the HTML. Pure and deterministic.
#[test]
fn timeline_renders_rows_tracks_and_privacy() {
    use pigeon_timeline::{Colour, Items, Toggle, parse, render_fragment};

    let t = parse("content/timeline.toml", TIMELINE_TOML).expect("parses");
    let kinds: Vec<(&str, &str, Colour, Toggle)> = t
        .tracks
        .iter()
        .map(|t| (t.id.as_str(), t.items.kind(), t.colour, t.toggle))
        .collect();
    assert_eq!(
        kinds,
        [
            ("service", "events", Colour::Green, Toggle::Fixed),
            ("trips", "events", Colour::Orange, Toggle::On),
            ("keepers", "groups", Colour::Pink, Toggle::Fixed),
            ("garages", "spans", Colour::Blue, Toggle::Off),
        ]
    );
    assert!(
        matches!(&t.tracks[3].items, Items::Spans { inside: Some(p), spans } if p == "keepers" && spans.len() == 2)
    );
    assert_eq!(t.tracks[0].line, Some(3), "items know their lines");

    let f = render_fragment(&t);
    assert_eq!(
        render_fragment(&t),
        f,
        "the same timeline renders the same bytes"
    );
    assert_eq!(
        parse("content/timeline.toml", TIMELINE_TOML).map(|t| render_fragment(&t)),
        Ok(f.clone())
    );
    let html = &f.html;
    assert_eq!((f.css, f.js), (pigeon_timeline::CSS, pigeon_timeline::JS));

    // Every year from 2016 to 2024, newest first, empty ones (2023) as their marker alone.
    let years: Vec<usize> = (2016..=2024)
        .rev()
        .map(|y| {
            html.find(&format!("></i>{y}</h2>"))
                .unwrap_or_else(|| panic!("{y}"))
        })
        .collect();
    assert!(years.windows(2).all(|w| w[0] < w[1]), "newest first");
    assert_eq!(html.matches("class=\"tl-year\"").count(), 9);
    // Months only where something starts or happens: May 2024, June 2022, August and January
    // 2021, March 2020, April 2017, November 2016; a year-dated event and a hidden month get an
    // unlabelled row. An end alone (February 2023) makes none.
    let months: Vec<&str> = html
        .match_indices("<div class=\"tl-month")
        .map(|(i, _)| {
            let row = &html[i..i + html[i..].find("</div>").unwrap()];
            row.split("<span>")
                .nth(1)
                .map_or("-", |s| s.trim_end_matches("</span>"))
        })
        .collect();
    assert_eq!(
        months,
        [
            "May", "June", "August", "January", "March", "-", "-", "April", "November"
        ]
    );
    assert!(!html.contains("February") && !html.contains("December"));

    // Dots: one shown track takes its colour; two shown tracks, ink; only hidden ones, hollow;
    // and every row names its tracks for the switches to repaint.
    let row = |needle: &str| timeline_row(html, needle);
    assert!(row("<span>May</span>").contains("data-tracks=\"service trips\""));
    assert!(row("<span>May</span>").contains("tl-dot tl-c-multi"));
    assert!(row("<span>June</span>").contains("tl-dot tl-c-pink"));
    assert!(row("<span>August</span>").contains("tl-dot tl-c-orange"));
    assert!(row("<span>January</span>").contains("data-tracks=\"garages\""));
    assert!(
        row("<span>January</span>").contains("tl-dot tl-hollow"),
        "garages are off"
    );
    assert!(row("<span>November</span>").contains("data-tracks=\"keepers garages\""));
    assert!(row("<span>November</span>").contains("tl-dot tl-c-pink"));
    // A month only hidden tracks mark is left out (the script brings it back with its track);
    // a month's line points right to its shown events and left to what shown starts beside it.
    assert!(row("<span>January</span>").starts_with("<div class=\"tl-month tl-off\""));
    assert!(row("<span>May</span>").starts_with("<div class=\"tl-month tl-to-ev\""));
    assert!(row("<span>June</span>").starts_with("<div class=\"tl-month tl-to-side\""));
    assert!(
        row("<span>November</span>").starts_with("<div class=\"tl-month tl-to-side\"")
            && row("<span>November</span>").contains("data-ev=\"\" data-side=\"keepers garages\"")
    );

    // Fixed tracks are labels; the others are switches (disabled until the script runs), shown
    // or hidden as their toggle says.
    assert!(html.contains("<span class=\"tl-key fixed tl-c-green\" data-track=\"service\" data-colour=\"green\" title=\"Always shown\">Service</span>"));
    assert!(html.contains("<span class=\"tl-key fixed tl-c-pink\" data-track=\"keepers\""));
    assert!(html.contains("<button type=\"button\" class=\"tl-key tl-c-orange\" data-track=\"trips\" data-colour=\"orange\" aria-pressed=\"true\" disabled>Trips</button>"));
    assert!(html.contains("<button type=\"button\" class=\"tl-key tl-c-blue\" data-track=\"garages\" data-colour=\"blue\" aria-pressed=\"false\" disabled>Garages</button>"));
    assert!(!html.contains("<button type=\"button\" class=\"tl-key tl-c-green\""));
    let tagged = |id: &str| -> Vec<&str> {
        html.split('<')
            .filter(|tag| tag.contains(&format!("data-track=\"{id}\"")) && !tag.contains("tl-key"))
            .collect()
    };
    assert!(
        tagged("garages").len() == 2 && tagged("garages").iter().all(|t| t.contains(" hidden"))
    );
    for id in ["service", "trips", "keepers"] {
        assert!(
            !tagged(id).is_empty() && tagged(id).iter().all(|t| !t.contains(" hidden")),
            "{id}"
        );
    }
    // Nested: the loan takes the left half, the garages the right; each goes full width while
    // the other is hidden.
    assert!(html.contains("class=\"tl-bar tl-child tl-c-pink tl-l tl-full\" data-track=\"keepers\" data-col=\"0\" data-partner=\"garages\""));
    assert!(html.contains("class=\"tl-bar tl-span tl-c-blue tl-nest tl-r\" data-track=\"garages\" data-col=\"0\" data-partner=\"keepers\""));
    // A span hands over on the dot of the month the next began; a group's gap is hatched and
    // named; events sort newest first within their month, links checked.
    assert!(html.contains("title=\"Mill Lane lock-up · Exampleton · Nov 2016 – Jan 2021\""));
    assert!(html.contains("data-hand=\"1\""));
    assert!(html.contains("class=\"tl-ground tl-gap tl-c-pink\""));
    // A group with children: outlined dashed in grey, the time no child covers finely hatched;
    // a group without children: a plain card.
    assert!(
        pigeon_timeline::CSS
            .contains(".tl-ground:not(.tl-solo) { border: 1px dashed var(--tl-line-strong);")
    );
    assert!(pigeon_timeline::CSS.contains("repeating-linear-gradient(135deg, transparent 0 7px,"));
    assert!(html.contains("class=\"tl-ground tl-solo tl-c-pink\""));
    assert!(html.contains("<span class=\"k\">Driven by the keeper</span>"));
    let (a, b, c) = (
        html.find("Ferry to the islands").unwrap(),
        html.find("Timing belt").unwrap(),
        html.find("MOT passed").unwrap(),
    );
    assert!(a < b && b < c);
    assert!(html.contains("<a href=\"/notes/timing-belt\"><span class=\"t\">Timing belt and water pump</span><time datetime=\"2024-05-14\">14 May 2024</time></a>"));

    // hide_month: placed by its month, printed by its year, nowhere else.
    assert!(html.contains(
        "<span class=\"t\">Bodywork after a hailstorm</span><time datetime=\"2018\">2018</time>"
    ));
    assert!(!html.contains("2018-07") && !html.contains("Jul 2018") && !html.contains("July"));
    assert!(html.contains("<span class=\"r\">2016 – 2020</span>"));
    assert!(!html.contains("Nov 2016 – Mar 2020") && !html.contains("2020-03"));

    // redact: a bar and a word for screen readers; the text is nowhere in the page.
    assert!(!html.contains("Quillon"));
    assert!(html.contains("<span class=\"t\"><span class=\"tl-redact\" aria-hidden=\"true\"></span><span class=\"tl-sr\">redacted</span> Doe</span>"));

    // No script needed to read it; the script is small, and guards every storage access.
    assert!(!html.contains("<script") && !html.to_lowercase().contains("javascript:"));
    assert!(f.js.len() < 5 * 1024, "{} bytes", f.js.len());
    for line in
        f.js.lines()
            .filter(|l| l.contains("localStorage") && !l.trim_start().starts_with("//"))
    {
        assert!(line.contains("try {") && line.contains("catch"), "{line}");
    }
    assert!(
        f.js.contains("if (k.tagName !== \"BUTTON\") return;"),
        "only switches remember"
    );
    assert!(f.css.contains("@media (max-width: 860px)") && f.css.contains("--tl-multi"));
    for c in Colour::ALL {
        assert!(f.css.contains(&format!(
            ".tl-c-{} {{ --c: var(--tl-{}); }}",
            c.name(),
            c.name()
        )));
    }
}

/// What the timeline refuses, each with its file and line and how to fix it: bad dates,
/// unknown keys, overlapping groups, a child outside its group, spans that end before they
/// begin, `inside` a track that is not groups, unsafe links, and redactions that do not occur
/// in their item or still show elsewhere.
#[test]
fn timeline_problems_name_file_and_line() {
    use pigeon_timeline::{Problem, parse};

    // The line of the item (its `[[…]]` header) that `needle` is in.
    let line_of = |text: &str, needle: &str| {
        let before = &text[..text.find(needle).unwrap()];
        before[..before.rfind("[[").unwrap()].matches('\n').count() + 1
    };
    let problems =
        |text: &str| -> Vec<Problem> { parse("content/timeline.toml", text).expect_err("refused") };
    let has = |ps: &[Problem], line: Option<usize>, words: &str| {
        ps.iter().any(|p| {
            p.file == "content/timeline.toml"
                && (line.is_none() || p.line == line)
                && p.message.contains(words)
        })
    };

    // Unknown keys, at their line.
    let text = TIMELINE_TOML.replace(
        "  title = \"MOT passed\"\n",
        "  title = \"MOT passed\"\n  colour = \"red\"\n",
    );
    let ps = problems(&text);
    let at = text[..text.find("colour = \"red\"").unwrap()]
        .matches('\n')
        .count()
        + 1;
    assert!(has(&ps, Some(at), "unknown field `colour`"), "{ps:#?}");
    let text = format!("title = \"x\"\n{TIMELINE_TOML}");
    assert!(has(&problems(&text), Some(1), "unknown field `title`"));
    assert_eq!(
        problems(&text)[0].to_string(),
        format!("content/timeline.toml:1: {}", problems(&text)[0].message)
    );

    // Bad dates: no month 13, no 30 February, two-digit years.
    let text = TIMELINE_TOML
        .replace("date = \"2024-05-02\"", "date = \"2024-13\"")
        .replace("date = \"2017-04-03\"", "date = \"2017-02-30\"")
        .replace("date = \"2021-08-20\"", "date = \"21-08-20\"");
    let ps = problems(&text);
    assert!(
        has(&ps, Some(line_of(&text, "2024-13")), "there is no month 13"),
        "{ps:#?}"
    );
    assert!(has(
        &ps,
        Some(line_of(&text, "2017-02-30")),
        "Feb 2017 has no day 30"
    ));
    assert!(has(
        &ps,
        Some(line_of(&text, "21-08-20")),
        "write \"YYYY\", \"YYYY-MM\" or \"YYYY-MM-DD\""
    ));
    assert!(
        pigeon_timeline::Date::parse("2024-02-29").is_ok()
            && pigeon_timeline::Date::parse("2023-02-29").is_err()
    );

    // Overlapping groups; a child outside its group; a span that ends before it begins.
    let text = TIMELINE_TOML
        .replace(
            "  to = \"2020-03\"\n  hide_month",
            "  to = \"2020-06\"\n  hide_month",
        )
        .replace(
            "    from = \"2022-06\"\n    to = \"2023-02\"",
            "    from = \"2019-06\"\n    to = \"2023-02\"",
        )
        .replace(
            "  from = \"2016-11\"\n  to = \"2021-01\"",
            "  from = \"2021-11\"\n  to = \"2021-01\"",
        );
    let ps = problems(&text);
    assert!(
        has(
            &ps,
            Some(line_of(&text, "label = \"Quillon Doe\"")),
            "group `… Doe` overlaps `Robin Sample`"
        ),
        "{ps:#?}"
    );
    assert!(
        has(
            &ps,
            Some(line_of(&text, "label = \"Lent to")),
            "runs outside its group `Robin Sample` (Mar 2020 – now)"
        ),
        "{ps:#?}"
    );
    assert!(
        has(
            &ps,
            Some(line_of(&text, "label = \"Mill Lane")),
            "ends (`to = \"2021-01\"`) before it begins"
        ),
        "{ps:#?}"
    );
    assert!(
        ps.iter().all(|p| !p.message.contains("Quillon")),
        "problems keep redactions too"
    );

    // Kinds, colours, toggles, `inside`, links.
    let text = TIMELINE_TOML
        .replace("inside = \"keepers\"", "inside = \"trips\"")
        .replace("colour = \"orange\"", "colour = \"purple\"")
        .replace("toggle = \"on\"", "toggle = \"maybe\"")
        .replace(
            "href = \"/notes/timing-belt\"",
            "href = \"javascript:alert(1)\"",
        );
    let ps = problems(&text);
    assert!(has(&ps, None, "colour `purple` is not a role"), "{ps:#?}");
    assert!(has(&ps, None, "toggle `maybe`"), "{ps:#?}");
    let text = TIMELINE_TOML
        .replace("inside = \"keepers\"", "inside = \"trips\"")
        .replace(
            "href = \"/notes/timing-belt\"",
            "href = \"javascript:alert(1)\"",
        );
    let ps = problems(&text);
    assert!(
        has(
            &ps,
            Some(line_of(&text, "id = \"garages\"")),
            "names a track that is not kind \"groups\""
        ),
        "{ps:#?}"
    );
    assert!(
        has(
            &ps,
            Some(line_of(&text, "title = \"Timing belt")),
            "`href` `javascript:alert(1)`"
        ),
        "{ps:#?}"
    );

    // Redactions: the text must be in the item, never in a link, and nowhere else on the page.
    let text = TIMELINE_TOML.replace("redact = \"Quillon\"", "redact = \"Quilon\"");
    assert!(has(
        &problems(&text),
        None,
        "the `redact` text does not occur in this item's `label`"
    ));
    let text = TIMELINE_TOML.replace(
        "label = \"Harbour car park\"",
        "label = \"Quillon's car park\"",
    );
    let ps = problems(&text);
    assert!(
        has(
            &ps,
            Some(line_of(&text, "label = \"Quillon Doe\"")),
            "still appears elsewhere in the timeline"
        ),
        "{ps:#?}"
    );
    assert!(ps.iter().all(|p| !p.to_string().contains("Quillon")));
    let text = TIMELINE_TOML.replace(
        "  title = \"First service\"\n",
        "  title = \"First service\"\n  redact = \"service\"\n  href = \"/service\"\n",
    );
    assert!(has(
        &problems(&text),
        None,
        "occurs in `href`, which cannot be hidden"
    ));

    // Nothing dated at all.
    let empty = "[[track]]\nid = \"a\"\nlabel = \"A\"\nkind = \"events\"\ncolour = \"grey\"\n";
    assert!(has(&problems(empty), None, "no dated items"));
    let twice = format!(
        "{TIMELINE_TOML}\n[[track]]\nid = \"trips\"\nlabel = \"Again\"\nkind = \"events\"\ncolour = \"grey\"\n"
    );
    assert!(has(
        &problems(&twice),
        None,
        "track id `trips` is used twice"
    ));
}

/// `timeline@1` as a site: the page, its stylesheets and script, robots.txt, sitemap.xml and a
/// 404; versions selected by pin; problems by file; a digest tied to its version; and its
/// component's changelog.
#[test]
fn timeline_template_renders_a_site() {
    use pigeon_core::versions::{Component, Entry, Kind};
    use pigeon_timeline::{render, render_pinned};

    let out = render(&timeline_site()).expect("renders");
    assert_eq!((out.template, out.version), ("timeline@1", "1.0.2"));
    assert_eq!(out.digest, pigeon_timeline::digest());
    assert_eq!(render(&timeline_site()), Ok(out.clone()), "pure");
    assert_eq!(
        out.files.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "404.html",
            "apple-touch-icon.png",
            "assets/pigeon.css",
            "assets/timeline.css",
            "assets/timeline.js",
            "favicon-32.png",
            "index.html",
            "robots.txt",
            "sitemap.xml"
        ]
    );
    let text = |p: &str| String::from_utf8(out.files[p].0.clone()).unwrap();
    let index = text("index.html");
    for want in [
        "<title>The Wren</title>",
        "<h1>The Wren</h1><p class=\"tl-intro\">Every keeper, garage and service.</p>",
        &format!(
            "<link rel=\"stylesheet\" href=\"{}\">",
            pigeon_timeline::versioned("assets/pigeon.css", &out.files["assets/pigeon.css"].0)
        ),
        &format!(
            "<link rel=\"stylesheet\" href=\"{}\">",
            pigeon_timeline::versioned("assets/timeline.css", &out.files["assets/timeline.css"].0)
        ),
        &format!(
            "<script src=\"{}\" defer></script>",
            pigeon_timeline::versioned("assets/timeline.js", &out.files["assets/timeline.js"].0)
        ),
        "<a href=\"https://example.org/wren\">Source</a>",
        "<span>abc1234</span>",
    ] {
        assert!(index.contains(want), "{want}");
    }
    let fragment = pigeon_timeline::render_fragment(
        &pigeon_timeline::parse("content/timeline.toml", TIMELINE_TOML).unwrap(),
    );
    assert!(
        index.contains(&fragment.html),
        "the page embeds the fragment as it is"
    );
    assert_eq!(text("assets/timeline.js"), pigeon_timeline::JS);
    assert_eq!(text("assets/timeline.css"), pigeon_timeline::CSS);
    assert_eq!(
        text("assets/pigeon.css"),
        pigeon_landing::CSS,
        "one page stylesheet"
    );
    assert_eq!(
        out.files["assets/timeline.js"].1,
        "text/javascript; charset=utf-8"
    );
    assert_eq!(
        text("robots.txt"),
        "User-agent: *\nAllow: /\n\nSitemap: https://wren.example.org/sitemap.xml\n"
    );
    assert!(text("sitemap.xml").contains("<loc>https://wren.example.org/</loc>"));
    assert!(text("404.html").contains("Page not found") && !text("404.html").contains("<script"));
    for (path, (bytes, _)) in &out.files {
        assert!(
            !String::from_utf8_lossy(bytes).contains("Quillon"),
            "{path} keeps the redaction"
        );
    }

    // Problems: by file (and line), all at once.
    let mut bad = timeline_site();
    bad.site_toml = bad
        .site_toml
        .replace("intro =", "colour = \"red\"\nintro =");
    bad.timeline = None;
    bad.statics = ["robots.txt".to_string()].into();
    let problems: Vec<String> = render(&bad)
        .unwrap_err()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        problems
            .iter()
            .any(|p| p.starts_with(".pigeon/site.toml:6: unknown field `colour`")),
        "{problems:#?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p
                == "content/timeline.toml: the timeline is missing: add content/timeline.toml")
    );
    let mut clash = timeline_site();
    clash.statics = ["assets/timeline.js".to_string(), "notes/a.txt".to_string()].into();
    let problems = render(&clash).unwrap_err();
    assert_eq!(problems.len(), 1);
    assert_eq!(
        problems[0].to_string(),
        "static/assets/timeline.js: /assets/timeline.js is generated by timeline@1; remove this file"
    );
    let mut two = timeline_site();
    two.site_toml = two.site_toml.replace("timeline@1", "timeline@2");
    assert!(
        render(&two).unwrap_err()[0]
            .message
            .contains("carries no timeline@2")
    );
    let pinned = render_pinned(&timeline_site(), &|v| v == "1.0.3").unwrap_err();
    assert!(
        pinned[0]
            .message
            .contains("carries timeline@1 versions 1.0.2; the instance's pin allows none")
    );
    let mut named = timeline_site();
    named.site_toml = named
        .site_toml
        .replace("Every keeper", "Quillon and every keeper");
    let problems = render(&named).unwrap_err();
    assert!(
        problems.len() == 1
            && problems[0].file == "content/timeline.toml"
            && problems[0]
                .message
                .contains("appears on the page (.pigeon/site.toml names it)"),
        "{problems:?}"
    );
    let mut blog = timeline_site();
    blog.site_toml = blog.site_toml.replace("timeline@1", "blog@1");
    assert!(
        render(&blog).unwrap_err()[0]
            .message
            .contains("not a timeline template")
    );

    // The digest covers every file the template serves as it is, tied to its version here: a
    // change to the stylesheet or script is a new version with a changelog line.
    let pinned = [(
        "1.0.2",
        "15ce68784272907df2f19c1f5757920ce39828a330086ef9e646f90427c5ae96",
    )];
    assert_eq!(pigeon_timeline::TEMPLATES.len(), pinned.len());
    for (t, (version, digest)) in pigeon_timeline::TEMPLATES.iter().zip(pinned) {
        assert_eq!(t.version, version);
        assert_eq!(
            pigeon_timeline::template_digest(t),
            digest,
            "timeline@{} {version} changed its files: add a version and a CHANGELOG line in \
             src/timeline/src/lib.rs, then pin its digest here",
            t.major
        );
    }
    for other in [
        pigeon_blog::renderer_digest(),
        pigeon_landing::renderer_digest(),
    ] {
        assert_ne!(pigeon_timeline::renderer_digest(), other);
    }
    let serves: Vec<&str> = pigeon_timeline::TEMPLATES
        .iter()
        .map(|t| t.version)
        .collect();
    let mut timeline = Component::new("timeline", Kind::Template, serves[0]).serving(&serves);
    timeline.changelog = pigeon_timeline::CHANGELOG
        .iter()
        .map(|e| Entry {
            version: e.version.into(),
            breaking: e.breaking,
            summary: e.summary.into(),
            migration: e.migration.map(str::to_string),
        })
        .collect();
    assert_eq!(timeline.problems(), Vec::<String>::new());
    assert_eq!(timeline.version.to_string(), pigeon_timeline::VERSION);
}

/// pigeon-sites sends `timeline@…` to the timeline renderer, with its own component, pin and
/// renderer digest, problems carrying their line; blogs and landings render as before.
#[test]
fn sites_template_dispatch_timeline() {
    use crate::sites_templates::{Parts, Template, render, split};

    assert_eq!(
        Template::of("template = \"timeline@1\"\n"),
        Template::Timeline
    );
    assert_eq!(
        Template::of("template = \"timeline@3\"\n"),
        Template::Timeline
    );
    assert_eq!(Template::of("template = \"timelines@1\"\n"), Template::Blog);
    assert_eq!(Template::Timeline.component(), "timeline");
    assert_eq!(
        Template::Timeline.renderer_digest(),
        pigeon_timeline::renderer_digest()
    );

    let site = timeline_site();
    let files = vec![
        (
            ".pigeon/site.toml".to_string(),
            site.site_toml.clone().into_bytes(),
        ),
        (
            "content/timeline.toml".to_string(),
            TIMELINE_TOML.as_bytes().to_vec(),
        ),
        ("content/index.toml".to_string(), vec![0xff]),
        (
            "static/notes/timing-belt.txt".to_string(),
            b"New belt.".to_vec(),
        ),
    ];
    let s = split(files).expect("sorted");
    assert!(s.has_site_toml && s.parts.timeline.is_some() && s.parts.index.is_none());
    assert_eq!(
        s.statics,
        [("notes/timing-belt.txt".to_string(), b"New belt.".to_vec())]
    );
    let parts = Parts {
        base_url: site.base_url.clone(),
        commit: site.commit.clone(),
        ..s.parts
    };
    let only = |t: Template, v: &str| t == Template::Timeline && v == "1.0.2";
    let out = render(&parts, &only).expect("renders");
    assert_eq!(
        (out.kind, out.template, out.version),
        (Template::Timeline, "timeline@1", "1.0.2")
    );
    assert_eq!(out.renderer_digest, pigeon_timeline::renderer_digest());
    let alone = pigeon_timeline::render(&pigeon_timeline::Input {
        statics: ["notes/timing-belt.txt".to_string()].into(),
        ..timeline_site()
    })
    .expect("renders");
    assert_eq!((out.files, out.digest), (alone.files, alone.digest));
    assert!(
        render(&parts, &|t, _| t != Template::Timeline).is_err(),
        "its own pin"
    );
    let broken = Parts {
        timeline: Some(TIMELINE_TOML.replace("2024-05-02", "2024-5-2")),
        ..parts.clone()
    };
    let problems = render(&broken, &only).expect_err("a bad date");
    assert!(
        problems.iter().any(|p| p.file == "content/timeline.toml"
            && p.message
                .starts_with("line 15: `date`: `2024-5-2` is not a date")),
        "{problems:?}"
    );
    assert!(
        split(vec![
            (
                ".pigeon/site.toml".into(),
                b"template = \"timeline@1\"".to_vec()
            ),
            ("content/timeline.toml".into(), vec![0xff]),
        ])
        .is_err()
    );

    // The landing and the blog, through the same dispatch, exactly as their own renderers.
    let landing = Parts {
        site_toml: landing_site().site_toml,
        index: landing_site().index,
        commit: "abc1234".into(),
        ..Parts::default()
    };
    let via = render(&landing, &|_, _| true).expect("renders");
    assert_eq!(via.kind, Template::Landing);
    assert_eq!(
        via.files,
        pigeon_landing::render(&landing_site()).unwrap().files
    );
}

#[test]
fn sites_mounted_gate_protects_direct_assets_and_missing_paths() {
    use pigeon_capabilities::site_passkeys::mount::{ceremony_origin, mount_gate};
    use pigeon_core::site_auth::{self as auth, Config, Gate, Reserved};
    let host = "home-a.test";
    let config = Config {
        allow: vec!["visitor".into()],
    };
    let alpha = auth::mount_binding("home-a", "alpha", host, "alpha");
    let beta = auth::mount_binding("home-a", "beta", host, "beta");
    let alpha_key = auth::session_key(b"fixture", &alpha);
    let beta_key = auth::session_key(b"fixture", &beta);
    let token = auth::issue(&alpha_key, host, &auth::subject("standard", "visitor"), 100);
    let good = format!("{}={token}", auth::mount_cookie_name(&alpha));
    let forged = format!("{}={token}", auth::mount_cookie_name(&beta));

    for path in ["/alpha/assets/site.js", "/alpha/does-not-exist"] {
        assert_eq!(
            mount_gate(
                &config, "GET", path, "alpha", None, &alpha_key, &alpha, host, 200
            ),
            Some(Gate::SignIn)
        );
        assert_eq!(
            mount_gate(
                &config,
                "HEAD",
                path,
                "alpha",
                Some(&good),
                &alpha_key,
                &alpha,
                host,
                200
            ),
            Some(Gate::Pass)
        );
    }
    for cookie in [&good, &forged] {
        assert_eq!(
            mount_gate(
                &config,
                "GET",
                "/beta/assets/site.js",
                "beta",
                Some(cookie),
                &beta_key,
                &beta,
                host,
                200
            ),
            Some(Gate::SignIn)
        );
    }
    assert_eq!(
        mount_gate(
            &config,
            "GET",
            "/alphabet/secret",
            "alpha",
            Some(&good),
            &alpha_key,
            &alpha,
            host,
            200
        ),
        None
    );
    assert_eq!(
        mount_gate(
            &config,
            "POST",
            "/alpha/_pigeon/sign-in/finish",
            "alpha",
            None,
            &alpha_key,
            &alpha,
            host,
            200
        ),
        Some(Gate::Reserved(Reserved::SignInFinish))
    );
    assert!(ceremony_origin(host, "https://home-a.test", "same-origin"));
    assert!(!ceremony_origin(host, "null", "same-origin"));
    assert!(!ceremony_origin(host, "https://home-a.test", "cross-site"));
}

#[test]
fn sites_mounted_auth_return_stays_on_the_exact_mount() {
    use pigeon_core::site_auth::{binding, mount_binding, mounted_next};
    assert_eq!(
        mounted_next("docs", "/docs/page?view=print"),
        "/docs/page?view=print"
    );
    for path in [
        "",
        "/",
        "/docs",
        "/docs2/page",
        "/blog/secret",
        "/docs/../blog",
        "/docs/%2e%2e/blog",
        "/docs/%2F..%2Fblog",
        "/docs/%5c..",
        "//example.com",
        "https://example.com",
    ] {
        assert_eq!(mounted_next("docs", path), "/docs/", "{path}");
    }
    assert_ne!(
        mount_binding("owner", "docs", "home-a.test", "docs"),
        binding("owner", "docs", "home-a.test")
    );
}

#[test]
fn path_mounted_sites_publish_local_assets_and_navigation() {
    use crate::sites_templates::{Parts, render};
    use pigeon_core::site_publish::{base_url, mount_prefix};

    let target = |segment: &str| {
        json!({
            "kind": "path_mount", "hostname": "example.com", "segment": segment,
        })
    };
    let site = json!({"targets":[target("notes")]});
    assert_eq!(
        base_url(&site, "pigeon.dev").as_deref(),
        Some("https://example.com/notes")
    );
    assert_eq!(mount_prefix("https://example.com/notes/"), Some("/notes"));
    assert_eq!(mount_prefix("https://example.com/"), None);
    for invalid in ["", "notes/archive", "..", "foo%2fbar", "A", "-x"] {
        assert_eq!(
            base_url(&json!({"targets":[target(invalid)]}), "pigeon.dev"),
            None
        );
    }
    let sites = json!({"targets":[target("notes"), {"kind":"domain","hostname":"example.net"}]});
    assert_eq!(base_url(&sites, "pigeon.dev"), None);

    let html = |files: &std::collections::BTreeMap<String, (Vec<u8>, &'static str)>, path: &str| {
        String::from_utf8(files[path].0.clone()).unwrap()
    };
    let root = landing_site();
    let landing = render(
        &Parts {
            site_toml: root.site_toml,
            index: root.index,
            pages: root.pages,
            statics: root.statics,
            base_url: "https://example.com/intro".into(),
            commit: root.commit,
            ..Default::default()
        },
        &|_, _| true,
    )
    .unwrap();
    let landing_html = html(&landing.files, "index.html");
    assert!(landing_html.contains("href=\"/intro/assets/pigeon.css\""));
    assert!(landing_html.contains("href=\"/intro/\""));
    assert!(landing_html.contains("href=\"#main\""));
    assert!(html(&landing.files, "assets/pigeon.css").contains("url(\"/intro/mark/head.webp\")"));
    assert!(!landing.files.contains_key("intro/index.html"));

    let timeline = timeline_site();
    let timeline = render(
        &Parts {
            site_toml: timeline.site_toml,
            timeline: timeline.timeline,
            statics: timeline.statics,
            base_url: "https://example.com/history".into(),
            commit: timeline.commit,
            ..Default::default()
        },
        &|_, _| true,
    )
    .unwrap();
    assert!(html(&timeline.files, "index.html").contains("href=\"/history/favicon-32.png\""));
    assert!(html(&timeline.files, "sitemap.xml").contains("https://example.com/history/"));

    let blog = render(&Parts {
        site_toml: "template = \"blog@1\"\n\n[site]\ntitle = \"Example\"\ndescription = \"Notes.\"\n".into(),
        posts: vec![("2025-01-02-a.md".into(), "+++\ntitle = \"A\"\ndate = 2025-01-02\naliases = [\"old\"]\n+++\n[Internal](/somewhere/?x=1&y=2) [External](https://elsewhere.test/)\n".into())],
        statics: ["apple-touch-icon", "favicon-16x16", "favicon-32x32"].iter()
            .map(|f| format!("assets/images/site/{f}.png")).collect(),
        base_url: "https://example.com/notes".into(), commit_year: 2025, ..Default::default()
    }, &|_, _| true).unwrap();
    let pages: String = blog
        .files
        .values()
        .filter(|(_, kind)| kind.starts_with("text/html"))
        .map(|(bytes, _)| std::str::from_utf8(bytes).unwrap())
        .collect();
    assert!(
        pages.contains("href=\"/notes/somewhere/?x=1&amp;y=2\""),
        "{pages}"
    );
    assert!(pages.contains("href=\"https://elsewhere.test/\""));
    assert!(
        html(&blog.files, "old/index.html").contains("const target = \"https://example.com/notes/")
    );
    let manifest: Value = serde_json::from_slice(&blog.files["manifest.json"].0).unwrap();
    assert_eq!(manifest["start_url"], "/notes/");
    assert_eq!(manifest["scope"], "/notes/");
    assert!(html(&blog.files, "sitemap.xml").contains("https://example.com/notes/"));
    assert!(
        html(&blog.files, "posts/posts_feed.xml")
            .contains("https://example.com/notes/posts/posts_feed.xml")
    );
}

#[test]
fn mounted_publishing_checks_the_applied_access_mode_and_bucket() {
    use pigeon_capabilities::sites_scope::applied_mount_matches;
    let protected = json!({"id": "example", "site": {"passkeys": {"notes": {}}}});
    let public = json!({"id": "example"});
    let site = json!({"name": "notes", "bucket": "notes-release"});
    let applied = json!({"instance": "example", "site": "notes", "bucket": "notes-release", "protected": true});
    assert!(applied_mount_matches(&protected, &site, &applied));
    assert!(!applied_mount_matches(&public, &site, &applied));
    let mut old = applied.clone();
    old["protected"] = json!(false);
    assert!(!applied_mount_matches(&protected, &site, &old));
    assert!(applied_mount_matches(&public, &site, &old));
    old["bucket"] = json!("another-release");
    assert!(!applied_mount_matches(&public, &site, &old));
    assert!(!applied_mount_matches(&public, &site, &Value::Null));
}

#[test]
fn mounted_build_directory_uses_only_its_template_inputs() {
    use crate::sites_templates::split_at;
    let files = vec![
        (
            ".pigeon/site.toml".into(),
            b"template = \"landing\"".to_vec(),
        ),
        (
            "workloads/notes/.pigeon/site.toml".into(),
            b"template = \"blog\"".to_vec(),
        ),
        (
            "workloads/notes-old/.pigeon/site.toml".into(),
            b"template = \"timeline\"".to_vec(),
        ),
    ];
    let s = split_at(files.clone(), "workloads/notes").unwrap();
    assert!(s.has_site_toml);
    assert_eq!(s.parts.site_toml, "template = \"blog\"");
    assert!(!split_at(files, "workloads/nope").unwrap().has_site_toml);
}

#[test]
fn sites_migration_copies_exact_releases_and_verifies_private_preview() {
    use super::core::token_block_on as run;
    use pigeon_capabilities::instances::sites_migration_release::{
        copy, drill, preview_file, snapshot,
    };
    use pigeon_core::{
        r2,
        site_publish::{self, Owner, Store},
    };

    let source = MemBucket::default();
    let destination = MemBucket::default();
    let owner = Owner {
        instance: "incumbent-a",
        site: "blog",
        base_url: "https://incumbent-a.test",
    };
    let make_release = |hash: &str, page: &[u8]| {
        run(site_publish::stage(
        &source,
        &json!({"instance": owner.instance, "site": owner.site, "base_url": owner.base_url, "commit": hash}),
        vec![
            ("/index.html".into(), page.to_vec(), "text/html".into()),
            ("/404.html".into(), b"not found".to_vec(), "text/html".into()),
            ("/assets/logo.svg".into(), b"<svg />".to_vec(), "image/svg+xml".into()),
        ],
        &mut |_| {},
    )).unwrap().release
    };
    let historical = make_release("previous", b"previous body");
    let active = make_release("current", b"current body");
    // Preserve exact pointer bytes, including an existing newline.
    run(source.put(r2::LIVE, "text/plain", format!("{active}\n").into_bytes())).unwrap();
    let before = source.0.borrow().clone();
    let legacy = "2787e522c49898a18dbf7e89c07883f70829681a";
    let legacy_key = r2::manifest_key(legacy);
    run(source.put(&legacy_key, "application/json", b"legacy manifest".to_vec())).unwrap();
    let orphan = r2::blob_key(&"a".repeat(64));
    run(source.put(&orphan, "text/plain", b"unreferenced".to_vec())).unwrap();
    let complete_source = source.0.borrow().clone();
    let reviewed = run(snapshot(&source, &owner)).unwrap();
    assert_eq!(reviewed.live_release, active);
    assert_eq!(reviewed.drill_release.as_deref(), Some(historical.as_str()));
    assert_eq!(reviewed.releases, 2);
    assert_eq!(reviewed.blobs, 4);
    assert_eq!(
        reviewed.bytes,
        before.values().map(|body| body.len() as u64).sum::<u64>()
    );
    let report = run(copy(&source, &destination, &owner, &reviewed)).unwrap();
    assert_eq!(report.written, before.len());
    assert_eq!(report.reused, 0);
    assert_eq!(&*destination.0.borrow(), &before);
    assert_eq!(&*source.0.borrow(), &complete_source);
    assert!(!destination.0.borrow().contains_key(&legacy_key));
    assert!(!destination.0.borrow().contains_key(&orphan));
    run(site_publish::activate(&source, legacy, None)).unwrap();
    assert!(run(snapshot(&source, &owner)).is_err());
    run(source.put(r2::LIVE, "text/plain", complete_source[r2::LIVE].clone())).unwrap();
    let replay = run(copy(&source, &destination, &owner, &reviewed)).unwrap();
    assert_eq!((replay.written, replay.reused), (0, before.len()));
    assert!(run(site_publish::staged(&destination, &historical, &owner)).is_ok());

    let root = run(preview_file(&destination, &owner, &active, "/"))
        .unwrap()
        .unwrap();
    assert_eq!(root.status, 200);
    assert_eq!(root.commit.as_deref(), Some("current"));
    assert_eq!(root.release, active);
    assert_eq!(root.body, b"current body");
    run(destination.put(&legacy_key, "application/json", b"legacy manifest".to_vec())).unwrap();
    assert!(run(drill(&destination, &owner, &reviewed)).is_err());
    destination.0.borrow_mut().remove(&legacy_key).unwrap();
    let drill_report = run(drill(&destination, &owner, &reviewed)).unwrap();
    assert_eq!(drill_report.published, historical);
    assert_eq!(drill_report.rollback, active);
    assert_eq!(drill_report.rollback_root_sha256, root.entry.blob);
    assert_ne!(drill_report.published_root_sha256, root.entry.blob);
    assert_eq!(&*destination.0.borrow(), &before);
    // The alternate manifest still resolves, but serving fails after the pointer
    // moves when its root blob is missing. Restore the original pointer exactly.
    let alternate_key = r2::blob_key(&drill_report.published_root_sha256);
    destination.0.borrow_mut().remove(&alternate_key).unwrap();
    let error = run(drill(&destination, &owner, &reviewed)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the reviewed pointer was restored")
    );
    assert_eq!(destination.0.borrow()[r2::LIVE], before[r2::LIVE]);
    let unlisted = run(preview_file(&destination, &owner, &active, "/no-file"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (unlisted.status, unlisted.body),
        (404, b"not found".to_vec())
    );
    assert!(run(preview_file(&destination, &owner, &historical, "/")).is_err());
    destination
        .0
        .borrow_mut()
        .insert(r2::blob_key(&root.entry.blob), b"wrong bytes".to_vec());
    assert!(run(preview_file(&destination, &owner, &active, "/")).is_err());
}

#[test]
fn sites_migration_refuses_stale_source_corrupt_blobs_and_conflicting_destination() {
    use super::core::token_block_on as run;
    use pigeon_capabilities::instances::sites_migration_release::{copy, snapshot};
    use pigeon_core::{
        r2,
        site_publish::{self, Owner},
    };

    let source = MemBucket::default();
    let owner = Owner {
        instance: "incumbent-a",
        site: "blog",
        base_url: "https://incumbent-a.test",
    };
    let active = run(site_publish::stage(
        &source,
        &json!({"instance": owner.instance, "site": owner.site, "base_url": owner.base_url}),
        vec![("/index.html".into(), b"right".to_vec(), "text/html".into())],
        &mut |_| {},
    ))
    .unwrap()
    .release;
    run(site_publish::activate(&source, &active, None)).unwrap();
    let reviewed = run(snapshot(&source, &owner)).unwrap();
    let untouched = MemBucket::default();
    let release_key = site_publish::release_key(&active);
    let metadata = source.0.borrow_mut().remove(&release_key).unwrap();
    assert!(run(copy(&source, &untouched, &owner, &reviewed)).is_err());
    assert!(untouched.0.borrow().is_empty());
    source
        .0
        .borrow_mut()
        .insert(release_key.clone(), metadata.clone());

    // Raw metadata drift changes the review even when it parses to the same release ID.
    let mut reformatted = metadata.clone();
    reformatted.push(b'\n');
    source
        .0
        .borrow_mut()
        .insert(release_key.clone(), reformatted);
    assert!(run(copy(&source, &untouched, &owner, &reviewed)).is_err());
    assert!(untouched.0.borrow().is_empty());
    source.0.borrow_mut().insert(release_key, metadata);

    let blob = source
        .0
        .borrow()
        .keys()
        .find(|key| key.starts_with("blobs/"))
        .unwrap()
        .clone();
    source
        .0
        .borrow_mut()
        .insert(blob.clone(), b"wrong".to_vec());
    assert!(run(copy(&source, &untouched, &owner, &reviewed)).is_err());
    assert!(!untouched.0.borrow().contains_key(r2::LIVE));
    source
        .0
        .borrow_mut()
        .insert(blob.clone(), b"right".to_vec());

    let conflicted = MemBucket::default();
    conflicted
        .0
        .borrow_mut()
        .insert(blob.clone(), b"other".to_vec());
    assert!(run(copy(&source, &conflicted, &owner, &reviewed)).is_err());
    assert_eq!(conflicted.0.borrow()[&blob], b"other");
    assert!(!conflicted.0.borrow().contains_key(r2::LIVE));
}

#[test]
fn sites_migration_preview_rewrites_only_staged_site_paths() {
    use pigeon_capabilities::instances::sites_migration::render_preview;

    let html = render_preview(
        "https://incumbent-a.test",
        "/posts/example/",
        "/site-stage-preview/review-id/",
        r#"<html><base href="https://outside.example/"><meta http-equiv="refresh" content="0;url=/console"><script>crossOrigin()</script><link rel="stylesheet" href="/style.css"><img src="../../img.jpg" srcset="/outside.jpg 2x"><a href="https://incumbent-a.test/about/?q=1#start">About</a><a href="https://outside.example/track">External</a></html>"#,
    )
    .unwrap();
    assert!(html.contains("href=\"/site-stage-preview/review-id/style.css\""));
    assert!(html.contains("src=\"/site-stage-preview/review-id/img.jpg\""));
    assert!(html.contains("href=\"/site-stage-preview/review-id/about/?q=1#start\""));
    for removed in ["outside.example", "http-equiv", "srcset", "crossOrigin"] {
        assert!(!html.contains(removed), "{html}");
    }
}
