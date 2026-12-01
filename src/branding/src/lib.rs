//! The `branding` template and its renderer, a peer of `landing` (docs/plans/branding.md): a
//! repository (`.pigeon/site.toml`, `content/index.toml`, `static/`) in, a one-page brand site
//! out: a dotted hero with the mark, the wordmark and a headline whose last word types itself,
//! a grid of feature tiles, numbered steps, and a footer.
//!
//! Its own crate (`pigeon-branding`); it uses only `serde`, `toml` and `sha2`, and builds
//! natively for the smoke suite.
//!
//! Pure: no I/O, no clock, no environment. The same [`Input`] always renders the same bytes.
//! What looks random (the order of the typed words, the paths through the hero's dots) comes
//! from a seed derived from the content and the commit ([`seed`]).
//!
//! **No scripts, ever.** A branding site is served on the apex, beside the console's origin,
//! under a CSP with no `script-src` (docs/plans/platform-self-hosting.md). Every moving part is
//! CSS or SVG computed here: the typed headline is per-word keyframes over per-letter spans
//! ([`typing`]), the hero's dots are SVG paths revealed by animated masks ([`dots`]), and the
//! footer's toggle is a checkbox and a label. The pages carry no `<script`, no `javascript:`
//! and no `on…=` attribute, and every link is a site path, a fragment, or an `http(s)` or
//! `mailto` URL.
//!
//! The stylesheet (`v1/branding.css`) and the images are embedded at compile time, so
//! [`template_digest`] covers them: a change to either is a new template version (the smoke
//! suite ties the digest to the version).

pub mod content;
pub mod dots;
pub mod pages;
pub mod repo;
pub mod site;
pub mod typing;

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

/// The newest template a consumer can name in `site.toml`.
pub const TEMPLATE: &str = "branding@1";

/// The newest exact version this build carries. A deploy records the one it used.
pub const VERSION: &str = "1.1.0";

/// The stylesheet, served at [`CSS_PATH`]: the pigeon.dev tokens (pink accent, light and dark)
/// and every part of the page.
pub const CSS: &str = include_str!("v1/branding.css");

/// The images the pages name: site path, bytes, content type. The mark is at
/// `/mark/head.webp`, where the apex also serves it.
pub const ASSETS: [(&str, &[u8], &str); 3] = [
    (
        "mark/head.webp",
        include_bytes!("../../core/assets/mark-head.webp"),
        "image/webp",
    ),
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

/// Where the stylesheet is served, without the leading slash.
pub const CSS_PATH: &str = "assets/branding.css";

/// One template version this build carries.
#[derive(Clone, Copy, Debug)]
pub struct Template {
    /// What `site.toml` names, such as `branding@1`.
    pub name: &'static str,
    /// The major version the name stands for.
    pub major: u64,
    /// The exact version, `MAJOR.MINOR.PATCH`.
    pub version: &'static str,
    /// The stylesheet this version serves at [`CSS_PATH`].
    pub css: &'static str,
    /// The images this version serves: site path, bytes, content type.
    pub assets: &'static [(&'static str, &'static [u8], &'static str)],
}

/// Every template version this build carries, newest first.
pub const TEMPLATES: &[Template] = &[Template {
    name: TEMPLATE,
    major: 1,
    version: VERSION,
    css: CSS,
    assets: &ASSETS,
}];

/// One line of the template's changelog.
#[derive(Clone, Copy, Debug)]
pub struct Change {
    /// The version the change came in.
    pub version: &'static str,
    /// Whether an instance or a consumer repository must change something.
    pub breaking: bool,
    /// What changed, in a line.
    pub summary: &'static str,
    /// The work a breaking change needs; set when `breaking` is true.
    pub migration: Option<&'static str>,
}

/// The template's changelog, newest first.
pub const CHANGELOG: &[Change] = &[
    Change {
        version: "1.1.0",
        breaking: false,
        summary: "Reader-first blocks, all optional: quotes a reader may recognise (`familiar`), outcomes beside an example timeline (`outcomes`), a list to read before starting (`before`), and a story with a photo from static/ (`story`) beside a closing invitation (`closing`); steps without a picture; an `excuses` tile picture; the steps now come before the tiles.",
        migration: None,
    },
    Change {
        version: "1.0.0",
        breaking: false,
        summary: "The first version: a one-page brand site from content/index.toml (a dotted hero with the mark, a typed headline, feature tiles and numbered steps with small pictures, a footer with a second line), with no script: the motion is CSS and SVG computed at render time.",
        migration: None,
    },
];

/// What a deploy hands the renderer.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// `.pigeon/site.toml`.
    pub site_toml: String,
    /// `content/index.toml`, the page, if the repository has one.
    pub index: Option<String>,
    /// Every path under `static/`, relative to it.
    pub statics: BTreeSet<String>,
    /// The deployed commit, short. It seeds the page's order and paths.
    pub commit: String,
}

/// A rendered site.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Generated files by site path without a leading slash (`index.html`, `404.html`,
    /// `assets/branding.css`, the images): bytes and content type.
    pub files: BTreeMap<String, (Vec<u8>, &'static str)>,
    /// Paths under `static/` to serve as they are, at the same path.
    pub statics: Vec<String>,
    /// The selected template's name.
    pub template: &'static str,
    /// The selected template's exact version.
    pub version: &'static str,
    /// The template's digest: sha256 over its version and embedded files.
    pub digest: String,
}

/// Something wrong with the consumer's repository, and where.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Problem {
    /// The repository path, such as `content/index.toml`.
    pub file: String,
    /// The line, when known.
    pub line: Option<usize>,
    /// What is wrong and how to fix it.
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

/// The 1-based line of byte offset `at` in `text`.
pub(crate) fn line_of(text: &str, at: usize) -> usize {
    text[..at.min(text.len())].matches('\n').count() + 1
}

/// A TOML parse error as a problem in `file`, with its line when the parser knows it.
pub(crate) fn toml_problem(file: &str, text: &str, e: &toml::de::Error) -> Problem {
    Problem {
        file: file.into(),
        line: e.span().map(|s| line_of(text, s.start)),
        message: e.message().trim().to_string(),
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
    let index = match &input.index {
        Some(text) => content::parse_index(text, &mut problems),
        None => {
            problems.push(Problem {
                file: content::INDEX.into(),
                line: None,
                message: "the page is missing: add content/index.toml".into(),
            });
            None
        }
    };
    let Some((settings, major)) = settings else {
        problems.sort();
        return Err(problems);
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
                format!("this pigeon carries no branding@{major}; name {TEMPLATE} in `template`")
            } else {
                format!(
                    "this pigeon carries branding@{major} versions {}; the instance's pin allows none of them, so either the pin or `template` must move",
                    carried.join(", ")
                )
            },
        });
    }
    let (Some(index), Some(t)) = (index, chosen) else {
        problems.sort();
        problems.dedup();
        return Err(problems);
    };
    let seed = seed(input.index.as_deref().unwrap_or_default(), &input.commit);
    let site = pages::Site {
        settings: &settings,
        css_href: format!("/{CSS_PATH}?v={}", short_hash(t.css.as_bytes())),
    };
    let mut files: BTreeMap<String, (Vec<u8>, &'static str)> = BTreeMap::new();
    let html = "text/html; charset=utf-8";
    files.insert(
        "index.html".into(),
        (pages::index(&site, &index, seed).into_bytes(), html),
    );
    files.insert(
        "404.html".into(),
        (pages::not_found(&site).into_bytes(), html),
    );
    files.insert(
        CSS_PATH.into(),
        (t.css.as_bytes().to_vec(), "text/css; charset=utf-8"),
    );
    for (path, bytes, kind) in t.assets {
        files.insert((*path).to_string(), (bytes.to_vec(), kind));
    }
    if let Some(photo) = index
        .story
        .as_ref()
        .and_then(|s| s.get_ref().photo.as_ref())
        && let Some(path) = content::photo_path(&photo.src)
        && !input.statics.contains(path)
    {
        problems.push(Problem {
            file: content::INDEX.into(),
            line: None,
            message: format!(
                "[story.photo] `src` `{}` is not in the repository: add static/{path}",
                photo.src
            ),
        });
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
        problems.sort();
        problems.dedup();
        return Err(problems);
    }
    Ok(Output {
        files,
        statics: input.statics.iter().cloned().collect(),
        template: t.name,
        version: t.version,
        digest: template_digest(t),
    })
}

/// The seed of a page's shuffles and paths: the first eight bytes of sha256 over the page's
/// content and the commit. A new commit reorders the typed words and redraws the dots; the
/// same content at the same commit always renders the same bytes.
pub fn seed(index: &str, commit: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(index.as_bytes());
    h.update([0]);
    h.update(commit.as_bytes());
    let d = h.finalize();
    u64::from_be_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]])
}

/// A small deterministic generator (SplitMix64) for the shuffles and paths.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// An integer in `lo..=hi` (`lo` when `hi < lo`).
    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % ((hi - lo + 1) as u64)) as i32
    }

    /// Whether an event of probability `p` happens.
    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
}

/// The newest template's digest: sha256 over its name, version and embedded files.
pub fn digest() -> String {
    TEMPLATES.first().map(template_digest).unwrap_or_default()
}

/// A template's digest: sha256 over its name, version, stylesheet and images.
pub fn template_digest(t: &Template) -> String {
    let mut h = Sha256::new();
    h.update(t.name.as_bytes());
    h.update(t.version.as_bytes());
    h.update(CSS_PATH.as_bytes());
    h.update((t.css.len() as u64).to_be_bytes());
    h.update(t.css.as_bytes());
    for (path, bytes, kind) in t.assets {
        h.update(path.as_bytes());
        h.update(kind.as_bytes());
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(bytes);
    }
    hex(h)
}

/// Fingerprint the renderer sources separately from the selected template's assets.
pub fn renderer_digest() -> String {
    let mut h = Sha256::new();
    for source in [
        include_str!("lib.rs"),
        include_str!("site.rs"),
        include_str!("content.rs"),
        include_str!("pages.rs"),
        include_str!("typing.rs"),
        include_str!("dots.rs"),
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

/// The first ten hex digits of sha256 over `bytes`, for cache-busting `?v=`.
fn short_hash(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex(h)[..10].to_string()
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

/// Whether `link` is one the template may write into an `href`: a site path, a fragment, or an
/// `http(s)` or `mailto` URL. Anything else (`javascript:`, `data:`, a bare word) is refused.
pub fn safe_link(link: &str) -> bool {
    if link.is_empty() || link.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = link.to_ascii_lowercase();
    (link.starts_with('/') && !link.starts_with("//"))
        || link.starts_with('#')
        || lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
}
