//! The console's HTML shell (`/app`), its assets, its response headers and the redirects from
//! old console bookmarks. The shell holds no content of its own, because its scripts build
//! everything; it carries no inline script and no inline event handler, so the policy can forbid
//! both. The console's static assets are served with the same care.

use pigeon_core::design::escape;
use worker::{Headers, Response, Result};

/// The page's policy: its own scripts, styles, images and calls; inline styles for the design
/// system; images also from `data:` URLs, for profile pictures.
pub const CSP: &str = "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Where the console is served: `/app` (All spaces), `/app/<instance>` (a space's timeline),
/// `/app/<instance>/settings/<tab>` and `/app/<instance>/<area>/<view>`.
pub const BASE: &str = "/app"; // route: open

/// The shell's assets, in load order: one stylesheet and its scripts. Its fixtures
/// (`web/fixtures/`, `web/fixtures.html`) are never among them, so fixture mode cannot run on a
/// deployed host.
pub const ASSETS: &[(&str, &str, &str)] = &[
    (
        "/app/shell.css",
        "text/css; charset=utf-8",
        include_str!("web/shell.css"),
    ),
    (
        "/app/shell.js",
        "text/javascript; charset=utf-8",
        include_str!("web/shell.js"),
    ),
    (
        "/app/views.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views.js"),
    ),
    (
        "/app/views/data.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/data.js"),
    ),
    (
        "/app/views/sessions.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/sessions.js"),
    ),
    (
        "/app/views/site.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/site.js"),
    ),
    (
        "/app/views/options.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/options.js"),
    ),
    (
        "/app/views/capabilities.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/capabilities.js"),
    ),
    (
        "/app/views/access.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/access.js"),
    ),
    (
        "/app/views/platform.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/platform.js"),
    ),
    (
        "/app/views/timeline.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/timeline.js"),
    ),
    (
        "/app/views/settings.js",
        "text/javascript; charset=utf-8",
        include_str!("web/views/settings.js"),
    ),
];

/// Where the pigeon.dev mark's artwork is served, for the sign-in card. The policy loads images
/// only from this origin, so the console serves the apex pages' own bytes
/// ([`pigeon_core::home::Asset::MarkHead`]) here; the stylesheet names it relative to itself,
/// as `mark/head.webp`, so fixture mode finds it beside `shell.css` too.
pub const MARK: &str = "/app/mark/head.webp";

/// The body and Content-Type of the shell's asset at `path`: only those it loads.
pub fn asset_at(path: &str) -> Option<(&'static str, &'static str)> {
    ASSETS
        .iter()
        .find(|(url, _, _)| *url == path)
        .map(|(_, kind, body)| (*body, *kind))
}

/// Whether `path` is one of the console's pages, `/app` or below it, rather than an asset or
/// its op endpoint: no segment holds a dot, but for the instance's when an area follows it, so
/// the home instance's `/app/pigeon.dev/site` is a page (R1) and `/app/shell.css` is not.
pub fn is_page(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if path == BASE {
        return true;
    }
    let Some(rest) = path.strip_prefix(BASE).and_then(|r| r.strip_prefix('/')) else {
        return false;
    };
    if rest == "op" {
        return false;
    }
    match rest.split_once('/') {
        Some((_, after)) => !after.contains('.'),
        None => !rest.contains('.'),
    }
}

/// Where an old console bookmark goes, in one hop (C7).
#[derive(Debug, PartialEq, Eq)]
pub enum Bookmark {
    /// The console's root, the All spaces timeline.
    Root,
    /// A space's timeline, or the All spaces timeline at [`BASE`] when it names none: where a
    /// view the timeline replaced goes (docs/plans/console-timeline.md, phase 8).
    Timeline { instance: Option<String> },
    /// An area, and a view of it when the bookmark named one, of `instance`, or of the home
    /// instance when it names none.
    Area {
        instance: Option<String>,
        area: &'static str,
        view: Option<&'static str>,
    },
}

/// Where an old bookmark now opens: the timeline, or an area and a view of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    /// The timeline: the space's, when the link named one, else All spaces.
    Timeline,
    Area(&'static str, Option<&'static str>),
}

/// An old bookmark's path and where it now opens. `/` opens the console's root. The Inbox and
/// Cost the first three went to were retired: they open the All spaces timeline.
pub const BOOKMARKS: &[(&str, To)] = &[
    ("/approvals", To::Timeline),                        // route: redirect
    ("/instances", To::Area("instances", Some("list"))), // route: redirect
    ("/architecture", To::Area("platform", Some("architecture"))), // route: redirect
    ("/access", To::Area("access", None)),               // route: redirect
    ("/settings", To::Area("access", None)),             // route: redirect
    ("/secrets", To::Area("access", Some("secrets"))),   // route: redirect
    ("/tokens", To::Area("access", Some("tokens"))),     // route: redirect
    ("/cost", To::Timeline),                             // route: redirect
    ("/gateways", To::Timeline),                         // route: redirect
];

/// The first console's `/app?tab=&subtab=` links: [tab, subtab or none, where it opens]. The
/// first match wins; a tab's row without a subtab matches any subtab not listed. Approvals,
/// Cost and Sessions' main tab went to views the timeline replaced, so they open the timeline.
pub const OLD_TABS: &[(&str, Option<&str>, To)] = &[
    ("approvals", None, To::Timeline),
    ("instances", None, To::Area("instances", Some("list"))),
    (
        "architecture",
        None,
        To::Area("platform", Some("architecture")),
    ),
    (
        "management",
        Some("credentials"),
        To::Area("access", Some("secrets")),
    ),
    (
        "management",
        Some("people"),
        To::Area("access", Some("people")),
    ),
    (
        "management",
        Some("delegation"),
        To::Area("access", Some("people")),
    ),
    ("management", None, To::Area("access", Some("secrets"))),
    ("cost", None, To::Timeline),
    (
        "sessions",
        Some("compare"),
        To::Area("sessions", Some("compare")),
    ),
    ("sessions", None, To::Timeline),
    (
        "settings",
        Some("models"),
        To::Area("platform", Some("models")),
    ),
    (
        "settings",
        Some("connections"),
        To::Area("platform", Some("endpoints")),
    ),
    (
        "settings",
        Some("people"),
        To::Area("access", Some("people")),
    ),
    (
        "settings",
        Some("access"),
        To::Area("access", Some("secrets")),
    ),
    (
        "settings",
        Some("capabilities"),
        To::Area("capabilities", None),
    ),
    ("settings", Some("site"), To::Area("site", Some("sites"))),
    ("settings", None, To::Area("overview", None)),
    ("home", None, To::Area("overview", None)),
];

impl To {
    /// The bookmark this opens, of `instance` when the link named one.
    fn of(self, instance: Option<String>) -> Bookmark {
        match self {
            To::Timeline => Bookmark::Timeline { instance },
            To::Area(area, view) => Bookmark::Area {
                instance,
                area,
                view,
            },
        }
    }
}

/// Whether `id` may be carried from an old link into a console URL as an instance id: a
/// dotted one too, such as the home instance's `pigeon.dev` (R1).
fn instance_like(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
}

/// Where the old bookmark at `path` with `query` goes; none for anything else, including the
/// console's own pages. A console page of a view the timeline replaced
/// (`/app/<instance>/inbox`, `…/jobs/runs`, `…/site/deployments`; see
/// [`crate::console::sections::RETIRED`]) is one too: it goes to that space's timeline.
pub fn bookmark(path: &str, query: Option<&str>) -> Option<Bookmark> {
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Some(Bookmark::Root);
    }
    if let Some((_, to)) = BOOKMARKS.iter().find(|(p, ..)| *p == path) {
        return Some(to.of(None));
    }
    if let Some(instance) = retired_page(path) {
        return Some(Bookmark::Timeline { instance });
    }
    if path != BASE {
        return None;
    }
    let parsed = worker::Url::parse(&format!("http://console/?{}", query?)).ok()?;
    let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    let instance = get("instance")
        .filter(|i| instance_like(i))
        .map(str::to_string);
    let to = match get("tab") {
        Some(tab) => {
            let sub = get("subtab");
            OLD_TABS
                .iter()
                .find(|(t, s, _)| *t == tab && s.is_some() && *s == sub)
                .or_else(|| OLD_TABS.iter().find(|(t, s, _)| *t == tab && s.is_none()))
                .map_or(To::Area("overview", None), |(.., to)| *to)
        }
        None if instance.is_some() => To::Area("overview", None),
        None => return None,
    };
    Some(to.of(instance))
}

/// The space a console page at `path` names when the page is a view the timeline replaced
/// ([`crate::console::sections::retired`]): `Some(Some(id))`; `Some(None)` when its id cannot be
/// carried into a URL, so it goes to the All spaces timeline. `None` for any other path.
fn retired_page(path: &str) -> Option<Option<String>> {
    let (id, rest) = page_instance(path)?;
    let mut parts = rest.trim_start_matches('/').split('/');
    let area = parts.next().filter(|a| !a.is_empty())?;
    let view = parts.next().filter(|v| !v.is_empty());
    crate::console::sections::retired(area, view).then(|| instance_like(&id).then_some(id))
}

/// The instance a console page at `path` names, decoded, with the rest of the path after it
/// (`/settings/data`, `/site/visitors`): for answering an old instance id with a redirect to its new one
/// (R1). `None` when the path names no instance. Pure.
pub fn page_instance(path: &str) -> Option<(String, &str)> {
    let rest = path.strip_prefix(BASE)?.strip_prefix('/')?;
    let (segment, after) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let id = percent_decode(segment);
    (!id.is_empty()).then_some((id, after))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The console's URL for `area`, and `view` when given, of instance `instance`. Each segment is
/// encoded as the shell's `encodeURIComponent` does, so an instance id such as
/// `pigeon-security/platform` stays one segment.
pub fn url(instance: &str, area: &str, view: Option<&str>) -> String {
    let (instance, area) = (segment(instance), segment(area));
    match view {
        Some(v) => format!("{BASE}/{instance}/{area}/{}", segment(v)),
        None => format!("{BASE}/{instance}/{area}"),
    }
}

/// The console's URL for a space's timeline (docs/plans/console-timeline.md), or the All spaces
/// timeline at [`BASE`] for none. The id is one segment and its dots are spelled `%2E`, as the
/// shell spells them: [`is_page`] serves a dotted last segment as a file, never a page, so the
/// home space's `pigeon.dev` timeline is `/app/pigeon%2Edev`.
pub fn space_url(instance: Option<&str>) -> String {
    match instance {
        Some(id) => format!("{BASE}/{}", segment(id).replace('.', "%2E")),
        None => BASE.to_string(),
    }
}

/// The console's URL for a space's settings sheet, open on `tab` when given.
pub fn settings_url(instance: &str, tab: Option<&str>) -> String {
    let instance = segment(instance);
    match tab {
        Some(t) => format!("{BASE}/{instance}/settings/{}", segment(t)),
        None => format!("{BASE}/{instance}/settings"),
    }
}

/// `s` percent-encoded as one URL path segment, keeping what `encodeURIComponent` keeps.
pub fn segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The shell, with the signed-in person's display name if the session is fresh. It never
/// carries `data-fixtures`, so `?fixtures=1` does nothing on a deployed host.
pub fn shell(site_name: &str, person: Option<&str>) -> String {
    let mut assets = String::from("<link rel=\"icon\" href=\"/console/icon.png\">\n");
    for (path, kind, _) in ASSETS {
        if kind.starts_with("text/css") {
            assets.push_str(&format!("<link rel=\"stylesheet\" href=\"{path}\">\n"));
        }
    }
    assets.push_str("<script src=\"/auth/passkey.js\" defer></script>\n");
    for (path, kind, _) in ASSETS {
        if kind.starts_with("text/javascript") {
            assets.push_str(&format!("<script src=\"{path}\" defer></script>\n"));
        }
    }
    let person = person.map_or_else(String::new, |name| {
        format!(" data-person=\"{}\"", escape(name))
    });
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1, viewport-fit=cover\">\n\
         <title>{site} · Console</title>\n{assets}</head><body>\n\
         <div id=\"pigeon-shell\" data-site=\"{site}\" data-base=\"{BASE}\"{person}></div>\n\
         <noscript><p>The console needs JavaScript.</p></noscript>\n\
         </body></html>",
        site = escape(site_name),
    )
}

/// The shell as a response, under the console's policy and the pages' other headers.
pub fn html(page: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "text/html; charset=utf-8")?;
    headers.set("Content-Security-Policy", CSP)?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Referrer-Policy", "no-referrer")?;
    headers.set("Cache-Control", "no-store")?;
    Ok(Response::ok(page)?.with_headers(headers))
}

/// One of the console's scripts or its stylesheet as a response.
pub fn asset(body: &str, content_type: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", content_type)?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Cache-Control", "no-store")?;
    Ok(Response::ok(body)?.with_headers(headers))
}

/// A permanent redirect to `location`, a path on this host: an old instance id's console page
/// to the same page of the id it was renamed to (R1's compat window).
pub fn moved(location: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Location", location)?;
    headers.set("Cache-Control", "no-store")?;
    Ok(Response::empty()?.with_status(301).with_headers(headers))
}

/// A redirect to `location`, a path on this host; a browser keeps the request's fragment, so
/// `/secrets#NAME` lands on Access › Secrets with `#NAME`.
pub fn redirect(location: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Location", location)?;
    headers.set("Cache-Control", "no-store")?;
    Ok(Response::empty()?.with_status(302).with_headers(headers))
}

/// The mark's artwork as a response, cached for a day like the apex pages' images.
pub fn mark() -> Result<Response> {
    use pigeon_core::home::{ASSET_CACHE, Asset};
    let headers = Headers::new();
    headers.set("Content-Type", Asset::MarkHead.content_type())?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Cache-Control", ASSET_CACHE)?;
    Ok(Response::from_bytes(Asset::MarkHead.bytes().to_vec())?.with_headers(headers))
}

/// The console's icon as a response, cached for an hour.
pub fn image(body: &[u8], content_type: &str) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", content_type)?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Cache-Control", "public, max-age=3600")?;
    Ok(Response::from_bytes(body.to_vec())?.with_headers(headers))
}
