//! The timeline: a reusable renderer for dated things on one vertical spine, and the
//! `timeline@1` template, a site of one timeline. See `docs/plans/timeline.md`.
//!
//! Its own crate (`pigeon-timeline`); it uses only `serde`, `toml` and `sha2`, and builds
//! natively for the smoke suite. Generic: it knows tracks of events, spans and groups of spans,
//! nothing of what they stand for.
//!
//! Pure: no I/O, no clock, no environment. The same input always renders the same bytes.
//!
//! Two ways in:
//! - [`render_fragment`]: a [`Timeline`] (from [`parse`], or built in code and checked with
//!   [`validate`]) to a [`Fragment`]: the HTML, and the stylesheet and script it needs. A
//!   template that embeds a timeline (`blog@2`) serves [`CSS`] and [`JS`] and writes the HTML
//!   where it wants it.
//! - [`render`]/[`render_pinned`]: a repository (`.pigeon/site.toml` naming `timeline@1`,
//!   `content/timeline.toml`, `static/`) to a static site.
//!
//! The page reads in order and in colour with no script: rows, columns and colours are computed
//! here. The script ([`JS`], under 5 KB) only moves bars onto their dots, fits the side columns,
//! runs the switches and remembers them (for tracks that are not fixed, in `localStorage`, every
//! access guarded), and re-aligns on resize.

pub(crate) mod html;
pub(crate) mod layout;
pub mod model;
pub mod pages;
pub mod redact;
pub mod repo;
pub mod site;

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

pub use model::{
    Colour, Date, Event, Group, Items, Redaction, Span, Timeline, Toggle, Track, parse, redactions,
    validate,
};

/// The newest template a consumer can name in `site.toml`.
pub const TEMPLATE: &str = "timeline@1";

/// The newest exact version this build carries. A deploy records the one it used.
pub const VERSION: &str = "1.0.2";

/// Where a `timeline@1` repository keeps its timeline.
pub const DATA: &str = "content/timeline.toml";

/// The timeline's stylesheet: its own tokens (the console's r5 values, light and dark, as
/// `--tl-*` on `.tl`, which a host page may override), the grid, the bars and the phone layout.
pub const CSS: &str = include_str!("v1/timeline.css");

/// The timeline's script: alignment, column fitting and the switches.
pub const JS: &str = include_str!("v1/timeline.js");

/// The page stylesheet of a `timeline@1` site: the apex's (`src/core/src/home.css`).
pub const PAGE_CSS: &str = include_str!("../../core/src/home.css");

/// The images the pages name: site path, bytes, content type.
pub const ASSETS: [(&str, &[u8], &str); 2] = [
    (
        "favicon-32.png",
        include_bytes!("../../core/assets/favicon-32.png"),
        "image/png",
    ),
    (
        "apple-touch-icon.png",
        include_bytes!("../../core/assets/apple-touch-180.png"),
        "image/png",
    ),
];

/// Where the page stylesheet is served, without the leading slash.
pub const CSS_PATH: &str = "assets/pigeon.css";
/// Where the timeline's stylesheet is served.
pub const TIMELINE_CSS_PATH: &str = "assets/timeline.css";
/// Where the timeline's script is served.
pub const JS_PATH: &str = "assets/timeline.js";

/// A link to a file the template serves: `/path?v=` and the first 12 hex digits of its SHA-256.
/// The site Worker serves by path alone, so the query only changes the URL when the bytes
/// change, and a browser holding the old file fetches the new one on the next page load.
pub fn versioned(path: &str, bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("/{path}?v={hex}")
}

/// A rendered timeline, for a page to embed: the HTML (one `<section class="tl">`) and the
/// stylesheet and script it needs, to serve or inline once per page.
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    pub html: String,
    pub css: &'static str,
    pub js: &'static str,
}

/// Renders a timeline that passed [`validate`] (as [`parse`]'s always has). An unchecked one
/// renders too and never panics (bad dates print as `?`, a timeline with nothing dated is an
/// empty grid), but may draw overlapping bars or leave a redaction's text elsewhere on the
/// page.
pub fn render_fragment(t: &Timeline) -> Fragment {
    Fragment {
        html: html::fragment(t, None),
        css: CSS,
        js: JS,
    }
}

/// [`render_fragment`] with the host page's own key in place of the timeline's: HTML placed
/// first in the `<section class="tl">`. The script runs any `.tl-key[data-track]` in it as the
/// timeline's own: a `<button>` with `data-track`, `data-colour` and `aria-pressed` (starting
/// `disabled`) is a switch, anything else a label. `blog@2` draws its "Show on the timeline" row
/// this way.
pub fn render_fragment_with_key(t: &Timeline, key: &str) -> Fragment {
    Fragment {
        html: html::fragment(t, Some(key)),
        css: CSS,
        js: JS,
    }
}

/// One template version this build carries.
#[derive(Clone, Copy, Debug)]
pub struct Template {
    /// What `site.toml` names, such as `timeline@1`.
    pub name: &'static str,
    /// The major version the name stands for.
    pub major: u64,
    /// The exact version, `MAJOR.MINOR.PATCH`.
    pub version: &'static str,
    /// The files this version serves as they are: site path, bytes, content type.
    pub files: &'static [(&'static str, &'static [u8], &'static str)],
}

/// The files `timeline@1` serves as they are.
const FILES_V1: [(&str, &[u8], &str); 5] = [
    (CSS_PATH, PAGE_CSS.as_bytes(), "text/css; charset=utf-8"),
    (TIMELINE_CSS_PATH, CSS.as_bytes(), "text/css; charset=utf-8"),
    (JS_PATH, JS.as_bytes(), "text/javascript; charset=utf-8"),
    ASSETS[0],
    ASSETS[1],
];

/// Every template version this build carries, newest first.
pub const TEMPLATES: &[Template] = &[Template {
    name: TEMPLATE,
    major: 1,
    version: VERSION,
    files: &FILES_V1,
}];

/// One line of the template's changelog.
#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub version: &'static str,
    pub breaking: bool,
    pub summary: &'static str,
    pub migration: Option<&'static str>,
}

/// The template's changelog, newest first.
pub const CHANGELOG: &[Change] = &[
    Change {
        version: "1.0.2",
        breaking: false,
        summary: "Pages link the stylesheets and script with `?v=` and a hash of each file, so a new version reaches readers on their next page load instead of after the browser's cache expires.",
        migration: None,
    },
    Change {
        version: "1.0.1",
        breaking: false,
        summary: "Quieter groups: a grey dashed outline and fine grey hatching; child spans drop their coloured edge and put the label and years on one line; an open group ends \"present\" and an open child shows only its start and a dash.",
        migration: None,
    },
    Change {
        version: "1.0.0",
        breaking: false,
        summary: "The first version: one timeline from content/timeline.toml (events, spans and groups of spans with optional group and child labels, fixed and switchable tracks, hidden months and redactions), readable with no script.",
        migration: None,
    },
];

/// What a deploy hands the renderer.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// `.pigeon/site.toml`.
    pub site_toml: String,
    /// `content/timeline.toml`, if the repository has one.
    pub timeline: Option<String>,
    /// Every path under `static/`, relative to it.
    pub statics: BTreeSet<String>,
    /// Where the site is canonically served, for the sitemap.
    pub base_url: String,
    /// The deployed commit, short, for the footer.
    pub commit: String,
}

/// A rendered site.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Generated files by site path without a leading slash: bytes and content type.
    pub files: BTreeMap<String, (Vec<u8>, &'static str)>,
    /// Paths under `static/` to serve as they are, at the same path.
    pub statics: Vec<String>,
    pub template: &'static str,
    pub version: &'static str,
    /// The template's digest: sha256 over its name, version and embedded files.
    pub digest: String,
}

/// Something wrong, and where: the file, the line when known, what is wrong and how to fix it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Problem {
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(l) => write!(f, "{}:{l}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

/// Renders the consumer's repository, or lists everything wrong with it.
pub fn render(input: &Input) -> Result<Output, Vec<Problem>> {
    render_pinned(input, &|_| true)
}

/// Renders with the newest carried template of the major `site.toml` names whose version
/// `allows` accepts, or lists everything wrong.
pub fn render_pinned(input: &Input, allows: &dyn Fn(&str) -> bool) -> Result<Output, Vec<Problem>> {
    let mut problems = Vec::new();
    let settings = site::parse(&input.site_toml, &mut problems);
    let timeline = match &input.timeline {
        Some(text) => match parse(DATA, text) {
            Ok(t) => Some(t),
            Err(ps) => {
                problems.extend(ps);
                None
            }
        },
        None => {
            problems.push(Problem {
                file: DATA.into(),
                line: None,
                message: "the timeline is missing: add content/timeline.toml".into(),
            });
            None
        }
    };
    let finish = |mut problems: Vec<Problem>| {
        problems.sort();
        problems.dedup();
        Err(problems)
    };
    let Some((settings, major)) = settings else {
        return finish(problems);
    };
    let chosen = TEMPLATES
        .iter()
        .find(|t| t.major == major && allows(t.version));
    if chosen.is_none() {
        let carried: Vec<&str> = TEMPLATES
            .iter()
            .filter(|t| t.major == major)
            .map(|t| t.version)
            .collect();
        problems.push(Problem {
            file: site::FILE.into(),
            line: None,
            message: if carried.is_empty() {
                format!("this pigeon carries no timeline@{major}; name {TEMPLATE} in `template`")
            } else {
                format!(
                    "this pigeon carries timeline@{major} versions {}; the instance's pin allows none of them, so either the pin or `template` must move",
                    carried.join(", ")
                )
            },
        });
    }
    let (Some(timeline), Some(t)) = (timeline, chosen) else {
        return finish(problems);
    };
    let base_url = input.base_url.trim_end_matches('/');
    let site = pages::Site {
        settings: &settings,
        base_url,
        commit: &input.commit,
    };
    let html = "text/html; charset=utf-8";
    let mut files: BTreeMap<String, (Vec<u8>, &'static str)> = BTreeMap::new();
    let fragment = render_fragment(&timeline);
    files.insert(
        "index.html".into(),
        (pages::index(&site, &fragment.html).into_bytes(), html),
    );
    files.insert(
        "404.html".into(),
        (pages::not_found(&site).into_bytes(), html),
    );
    files.insert(
        "robots.txt".into(),
        (
            pages::robots(&site).into_bytes(),
            "text/plain; charset=utf-8",
        ),
    );
    files.insert(
        "sitemap.xml".into(),
        (
            pages::sitemap(&site).into_bytes(),
            "application/xml; charset=utf-8",
        ),
    );
    for (path, bytes, kind) in t.files {
        files.insert((*path).to_string(), (bytes.to_vec(), kind));
    }
    // A redaction holds for the whole page: the site's title, intro and links must not name it.
    for model::Redaction { line, text: r, .. } in model::redactions(&timeline) {
        let named = ["index.html", "404.html", "sitemap.xml", "robots.txt"]
            .iter()
            .any(|p| redact::leaks(&String::from_utf8_lossy(&files[*p].0), r));
        if named {
            problems.push(Problem {
                file: DATA.into(),
                line,
                message: if redact::names_own_words(r, &["Skip to content", "Page not found", "Local build"]) {
                    "the text this item redacts is also words the page prints itself (a month, a label of the timeline); redact a longer or different text".into()
                } else {
                    "the text this item redacts appears on the page (.pigeon/site.toml names it); remove it there, or redact a different text".into()
                },
            });
        }
    }
    for path in files.keys() {
        if input.statics.contains(path) {
            problems.push(Problem {
                file: format!("static/{path}"),
                line: None,
                message: format!("/{path} is generated by {}; remove this file", t.name),
            });
        }
    }
    if !problems.is_empty() {
        return finish(problems);
    }
    Ok(Output {
        files,
        statics: input.statics.iter().cloned().collect(),
        template: t.name,
        version: t.version,
        digest: template_digest(t),
    })
}

/// The newest template's digest.
pub fn digest() -> String {
    TEMPLATES.first().map(template_digest).unwrap_or_default()
}

/// A template's digest: sha256 over its name, version and every file it serves as it is.
pub fn template_digest(t: &Template) -> String {
    let mut h = Sha256::new();
    h.update(t.name.as_bytes());
    h.update(t.version.as_bytes());
    for (path, bytes, kind) in t.files {
        h.update(path.as_bytes());
        h.update(kind.as_bytes());
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(bytes);
    }
    hex(h)
}

/// Fingerprint of the renderer's sources, apart from the template's files.
pub fn renderer_digest() -> String {
    let mut h = Sha256::new();
    for source in [
        include_str!("lib.rs"),
        include_str!("model.rs"),
        include_str!("layout.rs"),
        include_str!("html.rs"),
        include_str!("redact.rs"),
        include_str!("site.rs"),
        include_str!("pages.rs"),
        include_str!("repo.rs"),
    ] {
        h.update((source.len() as u64).to_be_bytes());
        h.update(source.as_bytes());
    }
    hex(h)
}

fn hex(h: Sha256) -> String {
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Escapes text for HTML text and attribute values.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Whether `link` may go in an `href`: a site path, a fragment, or an `http(s)` or `mailto`
/// URL. Anything else (`javascript:`, `data:`, a bare word) is refused.
pub fn safe_link(link: &str) -> bool {
    if link.is_empty()
        || link
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    let lower = link.to_ascii_lowercase();
    (link.starts_with('/') && !link.starts_with("//"))
        || link.starts_with('#')
        || lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
}
