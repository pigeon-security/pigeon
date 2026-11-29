//! The `blog` template and its renderer: a consumer repository (`.pigeon/site.toml`,
//! `content/posts`, `content/pages`, `static/`) in, a static site out. See `docs/plans/blog.md`.
//!
//! Its own crate (`pigeon-blog`), owned by the `pigeon-sites` Worker's lane
//! (docs/plans/workers-split.md); it uses only `serde`, `serde_json`, `toml`, `sha2`,
//! `pulldown-cmark` and `pigeon-timeline`, and builds natively for the smoke suite.
//!
//! Pure: no I/O, no clock, no environment. The same [`Input`] always renders the same bytes. The
//! renderer never sees a static file's bytes, only its path: the deploy copies `static/x` to `/x`.
//!
//! Two majors, chosen by `site.toml`'s `template`:
//! - `blog@1` is noisypigeon's Zola theme `site-template-blog` at 1.0.5 (see `v1/UPSTREAM.md`),
//!   with its templates written as Rust functions ([`pages`], [`feeds`]) and its Markdown
//!   rendered as Zola 0.23.6 renders it ([`markdown`]). Its URLs are Zola's, so links to a site
//!   built by the theme keep working.
//! - `blog@2` ([`v2`], [`pages2`]) keeps those URLs, content and feeds, with pigeon's look: a hero
//!   (picture, a headline that types its last words, a bio, link buttons) and a home page that is
//!   one timeline ([`pigeon_timeline`]) of the posts and, from `content/timeline.toml`, the other
//!   threads of a life.

pub mod content;
pub mod feeds;
pub mod markdown;
pub mod pages;
pub mod pages2;
pub mod repo;
pub mod site;
pub mod v2;

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

/// The newest template a consumer can name in `site.toml`.
pub const TEMPLATE: &str = "blog@2";

/// The newest exact version this build carries. A deploy records the one it used.
pub const VERSION: &str = "2.0.2";

/// `blog@1`'s name.
pub const TEMPLATE_V1: &str = "blog@1";

/// `blog@1`'s stylesheets, byte copies of upstream 1.0.5's, served at `/assets/css/`.
pub const CSS: [(&str, &str); 3] = [
    ("main.css", include_str!("v1/main.css")),
    ("tokens.css", include_str!("v1/tokens.css")),
    ("pigeon.css", include_str!("v1/pigeon.css")),
];

/// `blog@2`'s stylesheet: the console's r5 tokens with the blog's palette (accent purple, posts
/// orange, places green), the hero, the pages and the "Show on the timeline" row.
pub const CSS_V2: &str = include_str!("v2/blog.css");

/// `blog@2`'s script: the headline's typing, the bio's width and the switch row's alignment.
pub const JS_V2: &str = include_str!("v2/blog.js");

/// The pigeon mark in `blog@2`'s footer.
pub const MARK: &[u8] = include_bytes!("../../core/assets/mark-head.webp");

/// Where `blog@2` serves its files, without the leading slash.
pub const CSS_V2_PATH: &str = "assets/pigeon/blog.css";
/// `blog@2`'s script.
pub const JS_V2_PATH: &str = "assets/pigeon/blog.js";
/// The timeline's stylesheet ([`pigeon_timeline::CSS`]).
pub const TIMELINE_CSS_PATH: &str = "assets/pigeon/timeline.css";
/// The timeline's script ([`pigeon_timeline::JS`]).
pub const TIMELINE_JS_PATH: &str = "assets/pigeon/timeline.js";
/// The footer's pigeon mark.
pub const MARK_PATH: &str = "assets/pigeon/mark.webp";

/// The files `blog@2` serves as they are: site path, bytes, content type.
const FILES_V2: [(&str, &[u8], &str); 5] = [
    (CSS_V2_PATH, CSS_V2.as_bytes(), "text/css; charset=utf-8"),
    (
        JS_V2_PATH,
        JS_V2.as_bytes(),
        "text/javascript; charset=utf-8",
    ),
    (
        TIMELINE_CSS_PATH,
        pigeon_timeline::CSS.as_bytes(),
        "text/css; charset=utf-8",
    ),
    (
        TIMELINE_JS_PATH,
        pigeon_timeline::JS.as_bytes(),
        "text/javascript; charset=utf-8",
    ),
    (MARK_PATH, MARK, "image/webp"),
];

/// One template version this build carries.
#[derive(Clone, Copy, Debug)]
pub struct Template {
    /// What `site.toml` names, such as `blog@1`.
    pub name: &'static str,
    /// The major version the name stands for.
    pub major: u64,
    /// The exact version, `MAJOR.MINOR.PATCH`.
    pub version: &'static str,
    /// The stylesheets this version serves at `/assets/css/`: file name and text (`blog@1`).
    pub css: &'static [(&'static str, &'static str)],
    /// Other files this version serves as they are: site path, bytes, content type (`blog@2`).
    pub files: &'static [(&'static str, &'static [u8], &'static str)],
}

/// Every template version this build carries, newest first.
pub const TEMPLATES: &[Template] = &[
    Template {
        name: TEMPLATE,
        major: 2,
        version: VERSION,
        css: &[],
        files: &FILES_V2,
    },
    Template {
        name: TEMPLATE_V1,
        major: 1,
        version: "1.0.0",
        css: &CSS,
        files: &[],
    },
];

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
        version: "2.0.2",
        breaking: false,
        summary: "Pages link the stylesheets and scripts with `?v=` and a hash of each file, so a new version reaches readers on their next page load instead of after the browser's cache expires.",
        migration: None,
    },
    Change {
        version: "2.0.1",
        breaking: false,
        summary: "A month with more than one thing on the timeline is marked in the accent colour; carries timeline@1 1.0.1 (quieter group outline and hatching, plainer name boxes).",
        migration: None,
    },
    Change {
        version: "2.0.0",
        breaking: true,
        summary: "blog@2: pigeon's look (console tokens; purple, orange and green; light and dark), a hero (picture, a headline that types its last words, a bio, link buttons) and a home page that is a timeline of the posts plus the optional content/timeline.toml. Posts, pages, aliases, tags, the feed and the sitemap keep their URLs.",
        migration: Some(
            "In .pigeon/site.toml: set `template = \"blog@2\"`; replace `intro`, `avatar` and `[[site.nav]]` with `[site.hero]` (`image`, a file under static/, `image_alt`, `headline`, optional `line_break_after`, `typed` and `bio`) and `[[site.hero.link]]` (`title`, `href`); remove `look` and `banner`, and every feature but `feed`, `tags` and `math`. The home page is now a timeline of the posts instead of a list: add content/timeline.toml (timeline@1's format) for tracks beside them. An instance whose blog pin is `^1` stays on blog@1 until the pin moves.",
        ),
    },
    Change {
        version: "1.0.0",
        breaking: false,
        summary: "The state when versions began (docs/plans/versioning.md).",
        migration: None,
    },
];

/// What a deploy hands the renderer.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// `.pigeon/site.toml`.
    pub site_toml: String,
    /// `content/posts/*.md`: file name and text.
    pub posts: Vec<(String, String)>,
    /// `content/pages/*.md`: file name and text.
    pub pages: Vec<(String, String)>,
    /// `content/timeline.toml`, if the repository has one: `blog@2`'s home page draws its tracks
    /// beside the posts. `blog@1` ignores it.
    pub timeline: Option<String>,
    /// Every path under `static/`, relative to it, such as `assets/images/site/avatar.png`.
    pub statics: BTreeSet<String>,
    /// Where the site is canonically served, without a trailing slash, such as
    /// `https://example.com`. Used only where an absolute URL is required.
    pub base_url: String,
    /// The deployed commit, short, for the footer.
    pub commit: String,
    /// The commit's year, for the footer.
    pub commit_year: u16,
}

/// A rendered site.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Generated files by site path without a leading slash (`index.html`,
    /// `posts/x/index.html`, `assets/css/main.css`): bytes and content type.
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
    /// The repository path, such as `content/posts/2025-01-02-x.md`.
    pub file: String,
    /// What is wrong and how to fix it.
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.file, self.message)
    }
}

/// Renders the consumer's repository, or lists everything wrong with it.
pub fn render(input: &Input) -> Result<Output, Vec<Problem>> {
    render_pinned(input, &|_| true)
}

/// Renders with the newest carried template of the major `site.toml` names whose version
/// `allows` accepts, or lists everything wrong.
pub fn render_pinned(input: &Input, allows: &dyn Fn(&str) -> bool) -> Result<Output, Vec<Problem>> {
    if v2::names_v2(&input.site_toml) {
        return v2::render_pinned(input, allows);
    }
    // A name that is no carried major (`blog@3`, or `blog@02`, which is not how a major is
    // written) is refused before blog@1 reads the rest as its own.
    let named = toml::from_str::<toml::Table>(&input.site_toml)
        .ok()
        .and_then(|t| t.get("template")?.as_str().map(str::to_string));
    if let Some(name) = named
        && !site::major_of(&name).is_some_and(|m| TEMPLATES.iter().any(|t| t.major == m))
    {
        let carried: Vec<&str> = TEMPLATES.iter().map(|t| t.name).collect();
        return Err(vec![Problem {
            file: site::FILE.into(),
            message: format!(
                "template is `{name}`; this pigeon carries {}",
                carried.join(", ")
            ),
        }]);
    }
    let mut problems = Vec::new();
    let settings = site::parse_major(&input.site_toml, &mut problems);
    let posts = content::parse_all(content::Kind::Post, &input.posts, &mut problems);
    let pages = content::parse_all(content::Kind::Page, &input.pages, &mut problems);
    let Some((settings, features, major)) = settings else {
        problems.sort();
        return Err(problems);
    };
    let mut chosen = None;
    if let Some(major) = major {
        chosen = TEMPLATES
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
                message: format!(
                    "this pigeon carries blog@{major} versions {}; the instance's pin allows none of them, so either the pin or `template` must move",
                    carried.join(", ")
                ),
            });
        }
    }
    let site = Site::new(settings, features, posts, pages, input);
    site.check(&input.statics, &mut problems);
    let mut files = site.files();
    if let Some(t) = chosen {
        for (name, css) in t.css {
            files.insert(
                format!("assets/css/{name}"),
                (css.to_string(), "text/css; charset=utf-8"),
            );
        }
    }
    let template_name = chosen.map_or(TEMPLATE_V1, |t| t.name);
    for path in files.keys() {
        if input.statics.contains(path) {
            problems.push(Problem {
                file: format!("static/{path}"),
                message: format!("/{path} is generated by {template_name}; remove this file"),
            });
        }
    }
    let Some(t) = chosen.filter(|_| problems.is_empty()) else {
        problems.sort();
        problems.dedup();
        return Err(problems);
    };
    let files = files
        .into_iter()
        .map(|(path, (body, kind))| (path, (body.into_bytes(), kind)))
        .collect();
    Ok(Output {
        files,
        statics: input.statics.iter().cloned().collect(),
        template: t.name,
        version: t.version,
        digest: template_digest(t),
    })
}

/// The newest template's digest: sha256 over its name, version and embedded files.
pub fn digest() -> String {
    TEMPLATES.first().map(template_digest).unwrap_or_default()
}

/// A template's digest: sha256 over its name, version and embedded files.
pub fn template_digest(t: &Template) -> String {
    let mut h = Sha256::new();
    h.update(t.name.as_bytes());
    h.update(t.version.as_bytes());
    for (name, css) in t.css {
        h.update(name.as_bytes());
        h.update(css.as_bytes());
    }
    // blog@1 has no such files, so its digest is as it was before blog@2.
    for (path, bytes, kind) in t.files {
        h.update(path.as_bytes());
        h.update(kind.as_bytes());
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(bytes);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Fingerprint the renderer sources separately from the selected template's assets.
pub fn renderer_digest() -> String {
    let mut h = Sha256::new();
    for source in [
        include_str!("lib.rs"),
        include_str!("pages.rs"),
        include_str!("pages2.rs"),
        include_str!("v2.rs"),
        include_str!("feeds.rs"),
        include_str!("site.rs"),
        include_str!("content.rs"),
        include_str!("markdown.rs"),
        include_str!("repo.rs"),
    ] {
        h.update((source.len() as u64).to_be_bytes());
        h.update(source.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Everything the templates read: the settings, the features and the content, resolved.
#[derive(Clone, Debug)]
pub struct Site {
    /// `[site]` from `site.toml`, with the template's defaults filled in.
    pub settings: site::Settings,
    /// The effective features.
    pub features: site::Features,
    /// Posts, newest first; ties by file name.
    pub posts: Vec<content::Entry>,
    /// Pages, by file name.
    pub pages: Vec<content::Entry>,
    /// The `tags` taxonomy, by slug.
    pub tags: Vec<Tag>,
    /// [`Input::base_url`], without a trailing slash.
    pub base_url: String,
    /// [`Input::commit`].
    pub commit: String,
    /// [`Input::commit_year`].
    pub commit_year: u16,
}

/// One tag and its posts.
#[derive(Clone, Debug)]
pub struct Tag {
    /// The tag as written.
    pub name: String,
    /// Its URL segment: `/tags/{slug}/`.
    pub slug: String,
    /// Indexes into [`Site::posts`], newest first.
    pub posts: Vec<usize>,
}

impl Site {
    fn new(
        settings: site::Settings,
        features: site::Features,
        mut posts: Vec<content::Entry>,
        mut pages: Vec<content::Entry>,
        input: &Input,
    ) -> Self {
        let instant = |e: &content::Entry| e.date.as_ref().map(Date::instant);
        posts.sort_by(|a, b| {
            instant(b)
                .cmp(&instant(a))
                .then_with(|| a.path.cmp(&b.path))
        });
        pages.sort_by(|a, b| a.file.cmp(&b.file));
        let mut by_slug: BTreeMap<String, Tag> = BTreeMap::new();
        for (i, post) in posts.iter().enumerate() {
            for name in &post.tags {
                let slug = markdown::slugify(name);
                by_slug
                    .entry(slug.clone())
                    .or_insert_with(|| Tag {
                        name: name.clone(),
                        slug,
                        posts: Vec::new(),
                    })
                    .posts
                    .push(i);
            }
        }
        Site {
            settings,
            features,
            posts,
            pages,
            tags: by_slug.into_values().collect(),
            base_url: input.base_url.trim_end_matches('/').to_string(),
            commit: input.commit.clone(),
            commit_year: input.commit_year,
        }
    }

    /// The site's own paths: `/`, each entry, each alias, the tags. Site paths end in `/`.
    fn routes(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::from(["/".to_string(), "/tags/".to_string()]);
        for e in self.posts.iter().chain(&self.pages) {
            out.insert(e.path.clone());
            for a in &e.aliases {
                out.insert(alias_path(a));
            }
        }
        for t in &self.tags {
            out.insert(format!("/tags/{}/", t.slug));
        }
        out
    }

    /// Checks what only the whole site can: missing static files, links to no page, and two
    /// things answering one URL.
    fn check(&self, statics: &BTreeSet<String>, problems: &mut Vec<Problem>) {
        let need = |file: &str, what: &str, path: &str, problems: &mut Vec<Problem>| {
            if !statics.contains(path.trim_start_matches('/')) {
                problems.push(Problem {
                    file: file.to_string(),
                    message: format!("{what} `{path}` is not under static/: add static{path}"),
                });
            }
        };
        let toml = ".pigeon/site.toml";
        let s = &self.settings;
        for (what, path) in [("avatar", &s.avatar), ("social_preview", &s.social_preview)] {
            if let Some(path) = path {
                need(toml, what, path, problems);
            }
        }
        for icon in &s.icons {
            need(toml, "icon", &icon.src, problems);
        }
        for f in [
            "/assets/images/site/favicon-32x32.png",
            "/assets/images/site/favicon-16x16.png",
            "/assets/images/site/apple-touch-icon.png",
        ] {
            need(toml, "the template's favicon", f, problems);
        }
        for e in self.posts.iter().chain(&self.pages) {
            if let Some(img) = &e.og_image {
                need(&e.file, "og_image", img, problems);
            }
        }
        let routes = self.routes();
        let names_a_page = |link: &str| {
            let path = link.split(['#', '?']).next().unwrap_or(link);
            let slash = if path.ends_with('/') {
                path.to_string()
            } else {
                format!("{path}/")
            };
            routes.contains(&slash) || statics.contains(path.trim_start_matches('/'))
        };
        if let Some(page) = &s.author_page
            && !names_a_page(page)
        {
            problems.push(Problem {
                file: toml.into(),
                message: format!("author_page `{page}` names no page or post"),
            });
        }
        for item in &s.nav {
            if item.link.starts_with('/') && !names_a_page(&item.link) {
                problems.push(Problem {
                    file: toml.into(),
                    message: format!(
                        "nav `{}` links to `{}`, which names no page or post",
                        item.title, item.link
                    ),
                });
            }
        }
        let mut owners: BTreeMap<String, &str> = BTreeMap::new();
        for e in self.posts.iter().chain(&self.pages) {
            for path in
                std::iter::once(e.path.clone()).chain(e.aliases.iter().map(|a| alias_path(a)))
            {
                if let Some(other) = owners.insert(path.clone(), &e.file) {
                    problems.push(Problem {
                        file: e.file.clone(),
                        message: format!("{path} is also {other}'s; give each URL one owner"),
                    });
                }
            }
        }
        for path in owners.keys() {
            if path == "/" || path.starts_with("/tags/") || path == "/assets/" {
                problems.push(Problem {
                    file: owners[path].to_string(),
                    message: format!("{path} belongs to the template; choose another"),
                });
            }
        }
    }

    /// Every generated file: site path (no leading slash) to body and content type.
    pub fn files(&self) -> BTreeMap<String, (String, &'static str)> {
        let html = "text/html; charset=utf-8";
        let mut out = BTreeMap::new();
        out.insert("index.html".to_string(), (pages::index(self), html));
        for e in &self.posts {
            out.insert(file_of(&e.path), (pages::post(self, e), html));
        }
        for e in &self.pages {
            out.insert(file_of(&e.path), (pages::page(self, e), html));
        }
        for e in self.posts.iter().chain(&self.pages) {
            for a in &e.aliases {
                out.insert(
                    file_of(&alias_path(a)),
                    (pages::rendered_alias(self, &e.path), html),
                );
            }
        }
        out.insert("tags/index.html".into(), (pages::tags(self), html));
        for t in &self.tags {
            out.insert(
                format!("tags/{}/index.html", t.slug),
                (pages::tag(self, t), html),
            );
        }
        out.insert("404.html".into(), (pages::not_found(), html));
        out.insert(
            "posts/posts_feed.xml".into(),
            (feeds::atom(self), "application/atom+xml; charset=utf-8"),
        );
        out.insert(
            "sitemap.xml".into(),
            (feeds::sitemap(self), "application/xml; charset=utf-8"),
        );
        out.insert(
            "robots.txt".into(),
            (feeds::robots(self), "text/plain; charset=utf-8"),
        );
        out.insert(
            "manifest.json".into(),
            (feeds::manifest(self), "application/json"),
        );
        for (name, css) in CSS {
            out.insert(
                format!("assets/css/{name}"),
                (css.to_string(), "text/css; charset=utf-8"),
            );
        }
        out
    }
}

/// An alias as Zola writes it (`pages/names`, `/changelog/x/`) as a site path: `/pages/names/`.
pub fn alias_path(alias: &str) -> String {
    let a = alias.trim_matches('/');
    format!("/{a}/")
}

/// The file that serves a site path: `/posts/x/` is `posts/x/index.html`.
fn file_of(path: &str) -> String {
    format!("{}index.html", path.trim_start_matches('/'))
}

/// Escapes text for HTML and XML as Tera does: `& < > " ' /`.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            '/' => out.push_str("&#x2F;"),
            c => out.push(c),
        }
    }
    out
}

/// A JSON string for a `<script type="application/ld+json">`, with `<` as `<`.
pub fn json(s: &str) -> String {
    serde_json::Value::String(s.to_string())
        .to_string()
        .replace('<', "\\u003c")
}

/// A date from front matter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    /// Year, month (1 to 12), day, hour, minute, second, as written.
    pub ymdhms: (u16, u8, u8, u8, u8, u8),
    /// The offset from UTC in minutes, 0 when none was written.
    pub offset_min: i16,
    /// Whether a time was written (`2025-01-02T03:04:05Z`) or only a date (`2025-01-02`).
    pub has_time: bool,
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

impl Date {
    /// The year.
    pub fn year(&self) -> u16 {
        self.ymdhms.0
    }

    /// `%Y-%m-%d`.
    pub fn ymd(&self) -> String {
        let (y, m, d, ..) = self.ymdhms;
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// `%Y-%m-%dT%H:%M:%S%:z`, as the templates print dates: `2025-01-02T03:04:05+00:00`.
    pub fn iso(&self) -> String {
        let (_, _, _, h, mi, s) = self.ymdhms;
        format!(
            "{}T{h:02}:{mi:02}:{s:02}{}",
            self.ymd(),
            self.offset(':', false)
        )
    }

    /// The sitemap's `lastmod`, as Zola writes it: RFC 3339 (`Z` for UTC) when a time was
    /// written, else the date alone.
    pub fn lastmod(&self) -> String {
        if !self.has_time {
            return self.ymd();
        }
        let (_, _, _, h, mi, s) = self.ymdhms;
        format!(
            "{}T{h:02}:{mi:02}:{s:02}{}",
            self.ymd(),
            self.offset(':', true)
        )
    }

    /// `%b %-d`: `Jan 2`.
    pub fn month_day(&self) -> String {
        let (_, m, d, ..) = self.ymdhms;
        format!("{} {d}", &MONTHS[usize::from(m) - 1][..3])
    }

    /// `%Y %B %-d`: `2025 January 2`.
    pub fn long(&self) -> String {
        let (y, m, d, ..) = self.ymdhms;
        format!("{y} {} {d}", MONTHS[usize::from(m) - 1])
    }

    fn offset(&self, sep: char, z: bool) -> String {
        if z && self.offset_min == 0 {
            return "Z".into();
        }
        let sign = if self.offset_min < 0 { '-' } else { '+' };
        let m = self.offset_min.unsigned_abs();
        format!("{sign}{:02}{sep}{:02}", m / 60, m % 60)
    }

    /// The instant, in seconds, for ordering dates with different offsets.
    pub fn instant(&self) -> i64 {
        let (y, m, d, h, mi, s) = self.ymdhms;
        let (y, m) = (i64::from(y), i64::from(m));
        let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
        let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + i64::from(d);
        days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s)
            - i64::from(self.offset_min) * 60
    }
}
