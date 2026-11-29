//! `blog@2`: its `.pigeon/site.toml` (the `[site]` keys `blog@1` keeps, and `[site.hero]`), the
//! timeline its home page draws (the posts as a fixed events track, plus the tracks of
//! `content/timeline.toml`), and the render that puts them together with [`super::pages2`].
//!
//! Posts, pages, aliases, tags, the feed, the sitemap, `robots.txt`, the manifest and the 404
//! page are `blog@1`'s, at the same URLs. Unknown keys are refused; a problem names its file and,
//! when known, its line (`line 12: …`).

use std::ops::Range;

use serde::Deserialize;
use toml::Spanned;

use pigeon_timeline as tl;

use super::content::{self, Entry};
use super::site::{self, Features, Icon, Labels, Size, ThemeColor};
use super::{Input, Output, Problem, Site, TEMPLATES, pages2, template_digest};

/// The site's own timeline data, read when the repository has it.
pub const DATA: &str = "content/timeline.toml";

/// The id of the posts' track; a data track may not take it.
pub const POSTS_TRACK: &str = "posts";

/// The home page, where the timeline is drawn.
const HOME: &str = "index.html";

/// Words `blog@2`'s own pages print around the content.
const OWN_WORDS: &[&str] = &[
    "Skip to content",
    "Powered by Pigeon",
    "Home",
    "Tags",
    "Posts",
    "RSS",
    "Older",
    "Newer",
    "More posts",
    "Breadcrumb",
    "Elsewhere",
    "Nothing here yet.",
    "Redirect",
    "Click here",
    "Not Found",
];

/// `blog@2`'s features: `feed` (on by default), `tags` and `math`.
const FEATURES: [&str; 3] = ["feed", "tags", "math"];

/// Whether `site.toml` names `blog@2`: those files are this module's; every other goes to
/// `blog@1`'s renderer exactly as before.
pub fn names_v2(site_toml: &str) -> bool {
    toml::from_str::<toml::Table>(site_toml)
        .ok()
        .and_then(|t| t.get("template")?.as_str().and_then(site::major_of))
        == Some(2)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[allow(dead_code)]
    template: String,
    #[serde(default)]
    features: Vec<Spanned<String>>,
    site: Written,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    title: String,
    description: String,
    #[serde(default)]
    short_name: Option<String>,
    #[serde(default)]
    social_preview: Option<Spanned<String>>,
    #[serde(default)]
    author_page: Option<Spanned<String>>,
    #[serde(default)]
    author_name: Option<String>,
    #[serde(default)]
    alternate_names: Vec<String>,
    #[serde(default)]
    icons: Vec<Spanned<Icon>>,
    #[serde(default)]
    labels: Labels,
    #[serde(default)]
    theme_color: ThemeColor,
    #[serde(default)]
    og_image_size: Size,
    hero: WrittenHero,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenHero {
    image: Spanned<String>,
    image_alt: String,
    headline: Spanned<String>,
    #[serde(default)]
    line_break_after: Option<Spanned<String>>,
    #[serde(default)]
    typed: Option<Spanned<Vec<String>>>,
    #[serde(default)]
    bio: Option<String>,
    #[serde(default)]
    link: Vec<WrittenLink>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenLink {
    title: Spanned<String>,
    href: Spanned<String>,
}

/// One of the hero's link buttons.
#[derive(Clone, Debug)]
pub struct Link {
    /// The button's text.
    pub title: String,
    /// A site path, a #fragment, or an `http(s)` or `mailto` URL. `http(s)` ones open in a new
    /// tab, with an arrow, and are the person's JSON-LD `sameAs`.
    pub href: String,
}

/// `[site.hero]`.
#[derive(Clone, Debug)]
pub struct Hero {
    /// The picture beside the headline, a site path under `static/`.
    pub image: String,
    /// Its text alternative.
    pub image_alt: String,
    /// The headline's fixed text, before the typed words.
    pub headline: String,
    /// The word of `headline` that ends its first line on wide screens.
    pub line_break_after: Option<String>,
    /// The words typed after the headline, one after another; the last one stays.
    pub typed: Vec<String>,
    /// Markdown under the headline.
    pub bio: Option<String>,
    /// The link buttons, in order.
    pub links: Vec<Link>,
    /// The line of `image`, for a problem about it.
    pub image_line: usize,
}

impl Hero {
    /// The headline as one sentence, with the last typed words: what a screen reader reads.
    pub fn sentence(&self) -> String {
        match self.typed.last() {
            Some(w) => format!("{} {}", self.headline.trim_end(), w.trim()),
            None => self.headline.trim_end().to_string(),
        }
    }

    /// The headline split where the first line ends: (the first line, the rest). The rest keeps
    /// its leading space, so the text reads on when the break is not drawn.
    pub fn lines(&self) -> Option<(&str, &str)> {
        let word = self.line_break_after.as_deref()?;
        let at = word_end(&self.headline, word)?;
        Some(self.headline.split_at(at))
    }
}

/// Where `word` first ends as a whole word in `text` (followed by whitespace or the end), if it
/// does.
fn word_end(text: &str, word: &str) -> Option<usize> {
    if word.trim().is_empty() {
        return None;
    }
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let start = from + i;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(char::is_whitespace) {
            return Some(end);
        }
        from = start + word.len().max(1);
    }
    None
}

/// The settings of a `blog@2` site.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The `[site]` keys `blog@1` also has, in its shape, for the pages, feeds and checks both
    /// share. `intro`, `avatar`, `nav`, `look` and `banner` are not `blog@2`'s and stay unset.
    pub base: site::Settings,
    /// `[site.hero]`.
    pub hero: Hero,
    /// The effective features.
    pub features: Features,
}

fn line_of(text: &str, span: Range<usize>) -> usize {
    text[..span.start.min(text.len())].matches('\n').count() + 1
}

/// Parses a `blog@2` `site.toml`, adding a problem (with its line when known) for everything
/// wrong with it.
pub fn parse(text: &str, problems: &mut Vec<Problem>) -> Option<Settings> {
    let mut problem = |line: Option<usize>, message: String| {
        problems.push(Problem {
            file: site::FILE.into(),
            message: match line {
                Some(l) => format!("line {l}: {message}"),
                None => message,
            },
        });
    };
    let file: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            let line = e.span().map(|s| line_of(text, s));
            problem(line, e.message().trim().replace('\n', " "));
            return None;
        }
    };
    let at = |s: Range<usize>| Some(line_of(text, s));
    let mut features = Features {
        feed: true,
        tags: false,
        changelog: false,
        math: false,
        fonts: false,
        banner: false,
        commit: false,
    };
    for f in &file.features {
        let (name, on) = match f.get_ref().strip_prefix("no-") {
            Some(name) => (name, false),
            None => (f.get_ref().as_str(), true),
        };
        let flag = match name {
            "feed" => &mut features.feed,
            "tags" => &mut features.tags,
            "math" => &mut features.math,
            _ => {
                problem(
                    at(f.span()),
                    format!(
                        "features: `{}` is not a feature of blog@2; known: {} (or `no-` before one)",
                        f.get_ref(),
                        FEATURES.join(", ")
                    ),
                );
                continue;
            }
        };
        *flag = on;
    }
    let s = file.site;
    for (what, value) in [("title", &s.title), ("description", &s.description)] {
        if value.trim().is_empty() {
            problem(None, format!("site.{what} is empty"));
        }
    }
    for (what, path) in [
        ("social_preview", &s.social_preview),
        ("author_page", &s.author_page),
    ] {
        if let Some(p) = path
            && !p.get_ref().starts_with('/')
        {
            problem(
                at(p.span()),
                format!(
                    "site.{what} `{}` must be a site path starting with /",
                    p.get_ref()
                ),
            );
        }
    }
    for icon in &s.icons {
        if !icon.get_ref().src.starts_with('/') {
            problem(
                at(icon.span()),
                format!("site.icons: src `{}` must start with /", icon.get_ref().src),
            );
        }
    }
    let h = s.hero;
    let image = h.image.get_ref();
    if !image.starts_with('/') || image.starts_with("//") {
        problem(
            at(h.image.span()),
            format!(
                "site.hero.image `{image}` must be a site path starting with /, a file under static/"
            ),
        );
    }
    if h.headline.get_ref().trim().is_empty() {
        problem(at(h.headline.span()), "site.hero.headline is empty".into());
    }
    if let Some(word) = &h.line_break_after
        && word_end(h.headline.get_ref(), word.get_ref()).is_none()
    {
        problem(
            at(word.span()),
            format!(
                "site.hero.line_break_after `{}` is not a word of the headline; name the word its first line ends with",
                word.get_ref()
            ),
        );
    }
    let typed = h.typed.map(|t| (line_of(text, t.span()), t.into_inner()));
    if let Some((line, words)) = &typed
        && words.iter().any(|w| w.trim().is_empty())
    {
        problem(
            Some(*line),
            "site.hero.typed has an empty entry; each is the words typed after the headline".into(),
        );
    }
    let mut links = Vec::new();
    for l in h.link {
        let (title, href) = (l.title.get_ref(), l.href.get_ref());
        if title.trim().is_empty() {
            problem(
                at(l.title.span()),
                "site.hero.link: `title` is empty".into(),
            );
        }
        if !tl::safe_link(href) {
            problem(
                at(l.href.span()),
                format!(
                    "site.hero.link: `href` `{href}` must be a site path, a #fragment, or an http(s) or mailto URL"
                ),
            );
        }
        links.push(Link {
            title: l.title.into_inner(),
            href: l.href.into_inner(),
        });
    }
    let base = site::Settings {
        title: s.title,
        description: s.description,
        short_name: s.short_name,
        intro: None,
        avatar: None,
        social_preview: s.social_preview.map(Spanned::into_inner),
        author_page: s.author_page.map(Spanned::into_inner),
        author_name: s.author_name,
        alternate_names: s.alternate_names,
        nav: Vec::new(),
        icons: s.icons.into_iter().map(Spanned::into_inner).collect(),
        look: site::Look::default(),
        labels: s.labels,
        banner: None,
        theme_color: s.theme_color,
        og_image_size: s.og_image_size,
    };
    let image_line = line_of(text, h.image.span());
    Some(Settings {
        base,
        hero: Hero {
            image: h.image.into_inner(),
            image_alt: h.image_alt,
            headline: h.headline.into_inner(),
            line_break_after: h.line_break_after.map(Spanned::into_inner),
            typed: typed.map(|(_, w)| w).unwrap_or_default(),
            bio: h.bio.filter(|b| !b.trim().is_empty()),
            links,
            image_line,
        },
        features,
    })
}

/// A timeline problem as the blog reports it: the line, when known, leads the message.
fn from_timeline(p: tl::Problem) -> Problem {
    Problem {
        message: match p.line {
            Some(l) => format!("line {l}: {}", p.message),
            None => p.message,
        },
        file: p.file,
    }
}

/// The posts as a timeline track: fixed, orange, each linking to its post.
pub fn posts_track(posts: &[Entry]) -> tl::Track {
    let events = posts
        .iter()
        .filter_map(|p| {
            let (y, m, d, ..) = p.date.as_ref()?.ymdhms;
            Some(tl::Event {
                title: p.title.clone(),
                date: tl::Date {
                    year: y,
                    month: Some(m),
                    day: Some(d),
                },
                href: Some(p.path.clone()),
                hide_month: false,
                redact: None,
                line: None,
            })
        })
        .collect();
    tl::Track {
        id: POSTS_TRACK.into(),
        label: "Posts".into(),
        colour: tl::Colour::Orange,
        toggle: tl::Toggle::Fixed,
        items: tl::Items::Events(events),
        group_label: None,
        child_label: None,
        line: None,
    }
}

/// The home page's timeline: the posts (when there are any), then the data file's tracks. `None`
/// when there is nothing to draw.
fn timeline(
    posts: &[Entry],
    data: Option<tl::Timeline>,
    problems: &mut Vec<Problem>,
) -> Option<tl::Timeline> {
    let mut t = tl::Timeline::default();
    if !posts.is_empty() {
        t.tracks.push(posts_track(posts));
    }
    if let Some(data) = data {
        for track in &data.tracks {
            if track.id == POSTS_TRACK {
                problems.push(Problem {
                    file: DATA.into(),
                    message: format!(
                        "{}track id `{POSTS_TRACK}` is the blog's own (its posts); choose another",
                        track
                            .line
                            .map(|l| format!("line {l}: "))
                            .unwrap_or_default()
                    ),
                });
                return None;
            }
        }
        t.tracks.extend(data.tracks);
    }
    if t.tracks.is_empty() {
        return None;
    }
    let found = tl::validate(DATA, &t);
    if !found.is_empty() {
        problems.extend(found.into_iter().map(from_timeline));
        return None;
    }
    Some(t)
}

/// Renders a `blog@2` repository with the newest carried `blog@2` that `allows` accepts, or
/// lists everything wrong.
pub fn render_pinned(input: &Input, allows: &dyn Fn(&str) -> bool) -> Result<Output, Vec<Problem>> {
    let mut problems = Vec::new();
    let settings = parse(&input.site_toml, &mut problems);
    let posts = content::parse_all(content::Kind::Post, &input.posts, &mut problems);
    let pages = content::parse_all(content::Kind::Page, &input.pages, &mut problems);
    let data = match &input.timeline {
        Some(text) => match tl::parse(DATA, text) {
            Ok(t) => Some(t),
            Err(found) => {
                problems.extend(found.into_iter().map(from_timeline));
                None
            }
        },
        None => None,
    };
    let finish = |mut problems: Vec<Problem>| {
        problems.sort();
        problems.dedup();
        Err(problems)
    };
    let Some(settings) = settings else {
        return finish(problems);
    };
    let chosen = TEMPLATES.iter().find(|t| t.major == 2 && allows(t.version));
    if chosen.is_none() {
        let carried: Vec<&str> = TEMPLATES
            .iter()
            .filter(|t| t.major == 2)
            .map(|t| t.version)
            .collect();
        problems.push(Problem {
            file: site::FILE.into(),
            message: format!(
                "this pigeon carries blog@2 versions {}; the instance's pin allows none of them, so either the pin or `template` must move",
                carried.join(", ")
            ),
        });
    }
    let site = Site::new(
        settings.base.clone(),
        settings.features,
        posts,
        pages,
        input,
    );
    site.check(&input.statics, &mut problems);
    let hero = &settings.hero;
    if hero.image.starts_with('/') && !input.statics.contains(hero.image.trim_start_matches('/')) {
        problems.push(Problem {
            file: site::FILE.into(),
            message: format!(
                "line {}: site.hero.image `{}` is not under static/: add static{}",
                hero.image_line, hero.image, hero.image
            ),
        });
    }
    let had_data_problems = input.timeline.is_some() && data.is_none();
    let timeline = if had_data_problems {
        None
    } else {
        timeline(&site.posts, data, &mut problems)
    };
    let mut files = pages2::files(&site, hero, timeline.as_ref());
    // A redaction holds where the timeline is drawn: the home page must not name the redacted
    // text (the hero, the settings, the posts listed), in its text, its attributes or its
    // JSON-LD. Every other generated file (posts, pages, feed, sitemap, manifest, tags,
    // aliases) must not name the item as written, the redacted text in its context (so a post
    // may quote another person who shares a first name, but not the item's full label).
    if let Some(t) = &timeline {
        let read = |path: &str| files.get(path).map(|(b, _)| String::from_utf8_lossy(b));
        for tl::Redaction {
            line,
            text: r,
            written,
        } in tl::redactions(t)
        {
            let at = line.map(|l| format!("line {l}: ")).unwrap_or_default();
            if read(HOME).is_some_and(|home| tl::redact::leaks(&home, r)) {
                problems.push(Problem {
                    file: DATA.into(),
                    message: if tl::redact::names_own_words(r, OWN_WORDS) {
                        format!(
                            "{at}the text this item redacts is also words the site prints itself (a month, a label, a button); redact a longer or different text"
                        )
                    } else {
                        format!(
                            "{at}the text this item redacts appears in /{HOME}, where the timeline is drawn (.pigeon/site.toml or a post names it); remove it there, or redact a different text"
                        )
                    },
                });
            }
            let named = files
                .iter()
                .filter(|(path, _)| path.as_str() != HOME)
                .find(|(_, (body, _))| {
                    let body = String::from_utf8_lossy(body);
                    written.iter().any(|w| tl::redact::leaks(&body, w))
                })
                .map(|(path, _)| path);
            if let Some(path) = named {
                problems.push(Problem {
                    file: DATA.into(),
                    message: format!(
                        "{at}this item's text, with the part it redacts, appears in /{path} (.pigeon/site.toml or a post names it); remove it there, or redact a different text"
                    ),
                });
            }
        }
    }
    if let Some(t) = chosen {
        for (path, bytes, kind) in t.files {
            files.insert((*path).to_string(), (bytes.to_vec(), kind));
        }
    }
    for path in files.keys() {
        if input.statics.contains(path) {
            problems.push(Problem {
                file: format!("static/{path}"),
                message: format!("/{path} is generated by blog@2; remove this file"),
            });
        }
    }
    let Some(t) = chosen.filter(|_| problems.is_empty()) else {
        return finish(problems);
    };
    Ok(Output {
        files,
        statics: input.statics.iter().cloned().collect(),
        template: t.name,
        version: t.version,
        digest: template_digest(t),
    })
}
