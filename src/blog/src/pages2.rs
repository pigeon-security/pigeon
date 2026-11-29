//! The HTML of `blog@2`: the home page (the hero, then the timeline of the posts and the data
//! file's tracks, with a "Show on the timeline" row), posts, pages and tags in the same look, and
//! the files `blog@1` also writes (aliases, 404, feed, sitemap, robots, manifest), at the same
//! URLs. Text is escaped with [`pigeon_timeline::esc`]; links to the site's own pages are
//! root-relative and canonical, Open Graph and JSON-LD URLs absolute.
//!
//! No top bar: the hero introduces the site, and every other page leads home by its breadcrumb.
//! The footer is `© author year • RSS` on the left and "Powered by Pigeon" on the right, on the
//! edges of the page's column (the timeline's, on the home page).

use std::collections::BTreeMap;
use std::fmt::Write;

use pigeon_timeline::{self as tl, Items, Timeline, Toggle, esc, versioned};

use super::content::Entry;
use super::v2::Hero;
use super::{
    CSS_V2, CSS_V2_PATH, Date, JS_V2, JS_V2_PATH, MARK_PATH, Site, TIMELINE_CSS_PATH,
    TIMELINE_JS_PATH, Tag, alias_path, feeds, json, markdown, pages,
};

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

/// What a page puts in the frame.
struct Page<'a> {
    /// `home`, `post`, `page` or `tags`: the body's class `b2-{kind}`.
    kind: &'a str,
    title: String,
    description: String,
    /// The absolute canonical URL.
    canonical: String,
    og_type: &'a str,
    /// An absolute image URL for Open Graph, if any.
    image: Option<String>,
    /// JSON-LD and other `<head>` additions, already HTML.
    extra_head: String,
    content: String,
}

/// An absolute URL for a site path.
fn abs(site: &Site, path: &str) -> String {
    format!("{}{path}", site.base_url)
}

/// The frame every page shares: the head, the skip link, `<main>` and the footer.
fn frame(site: &Site, p: &Page) -> String {
    let s = &site.settings;
    let f = &site.features;
    let home = p.kind == "home";
    let mut o = String::with_capacity(4096 + p.content.len());
    o.push_str("<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    o.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\n");
    let _ = writeln!(o, "<title>{}</title>", esc(&p.title));
    o.push_str("<meta name=\"color-scheme\" content=\"light dark\">\n");
    let _ = writeln!(
        o,
        "<meta name=\"description\" content=\"{}\">",
        esc(&p.description)
    );
    let _ = writeln!(o, "<link rel=\"canonical\" href=\"{}\">", esc(&p.canonical));
    o.push_str("<link rel=\"icon\" href=\"/assets/images/site/favicon-32x32.png\" sizes=\"32x32\" type=\"image/png\">\n");
    o.push_str("<link rel=\"icon\" href=\"/assets/images/site/favicon-16x16.png\" sizes=\"16x16\" type=\"image/png\">\n");
    o.push_str(
        "<link rel=\"apple-touch-icon\" href=\"/assets/images/site/apple-touch-icon.png\">\n",
    );
    o.push_str("<link rel=\"manifest\" href=\"/manifest.json\">\n");
    let _ = writeln!(
        o,
        "<meta property=\"og:site_name\" content=\"{}\">\n<meta property=\"og:type\" content=\"{}\">\n<meta property=\"og:url\" content=\"{}\">\n<meta property=\"og:title\" content=\"{}\">\n<meta property=\"og:description\" content=\"{}\">",
        esc(&s.title),
        p.og_type,
        esc(&p.canonical),
        esc(&p.title),
        esc(&p.description)
    );
    if let Some(img) = &p.image {
        let _ = writeln!(o, "<meta property=\"og:image\" content=\"{}\">", esc(img));
        if p.og_type == "website" {
            let _ = writeln!(
                o,
                "<meta property=\"og:image:width\" content=\"{}\">\n<meta property=\"og:image:height\" content=\"{}\">",
                s.og_image_size.width, s.og_image_size.height
            );
        }
        let _ = writeln!(
            o,
            "<meta name=\"twitter:card\" content=\"summary_large_image\">\n<meta name=\"twitter:image\" content=\"{}\">",
            esc(img)
        );
    } else {
        o.push_str("<meta name=\"twitter:card\" content=\"summary\">\n");
    }
    let _ = writeln!(
        o,
        "<meta name=\"twitter:title\" content=\"{}\">\n<meta name=\"twitter:description\" content=\"{}\">",
        esc(&p.title),
        esc(&p.description)
    );
    if f.feed {
        let _ = writeln!(
            o,
            "<link rel=\"alternate\" type=\"application/atom+xml\" title=\"{}\" href=\"/posts/posts_feed.xml\">",
            esc(&s.title)
        );
    }
    let _ = writeln!(
        o,
        "<link rel=\"stylesheet\" href=\"{}\">",
        versioned(CSS_V2_PATH, CSS_V2.as_bytes())
    );
    if home {
        let _ = writeln!(
            o,
            "<link rel=\"stylesheet\" href=\"{}\">",
            versioned(TIMELINE_CSS_PATH, pigeon_timeline::CSS.as_bytes())
        );
    }
    if f.math && !home {
        o.push_str("<link rel=\"stylesheet\" href=\"https://cdn.jsdelivr.net/npm/katex@0.16.22/dist/katex.min.css\" integrity=\"sha384-5TcZemv2l/9On385z///+d7MSYlvIEw9FuZTIdZ14vJLqWphw7e7ZPuOiCHJcFCP\" crossorigin=\"anonymous\">\n");
    }
    let _ = writeln!(
        o,
        "<meta name=\"theme-color\" media=\"(prefers-color-scheme: light)\" content=\"{}\">\n<meta name=\"theme-color\" media=\"(prefers-color-scheme: dark)\" content=\"{}\">",
        esc(&s.theme_color.light),
        esc(&s.theme_color.dark)
    );
    o.push_str(&p.extra_head);
    if home {
        let _ = writeln!(
            o,
            "<script src=\"{}\" defer></script>\n<script src=\"{}\" defer></script>",
            versioned(TIMELINE_JS_PATH, pigeon_timeline::JS.as_bytes()),
            versioned(JS_V2_PATH, JS_V2.as_bytes())
        );
    }
    let _ = write!(
        o,
        "</head>\n<body class=\"b2 b2-{}\">\n<a class=\"skip\" href=\"#main\">Skip to content</a>\n<main id=\"main\">\n",
        p.kind
    );
    o.push_str(&p.content);
    o.push_str("\n</main>\n<footer class=\"foot\"><div class=\"wrap\">\n");
    let _ = write!(
        o,
        "<span class=\"foot-line\">© {} {}",
        esc(s.author()),
        site.commit_year
    );
    if f.feed {
        o.push_str(" <span class=\"dot\" aria-hidden=\"true\">•</span> <a href=\"/posts/posts_feed.xml\">RSS</a>");
    }
    let _ = write!(
        o,
        "</span>\n<span class=\"foot-line\">Powered by <a class=\"pigeon\" href=\"https://pigeon.dev\"><img src=\"/{MARK_PATH}\" alt=\"\" width=\"18\" height=\"18\">Pigeon</a></span>\n</div></footer>\n"
    );
    if f.math && !home {
        o.push_str("<script defer src=\"https://cdn.jsdelivr.net/npm/katex@0.16.22/dist/katex.min.js\" integrity=\"sha384-cMkvdD8LoxVzGF/RPUKAcvmm49FQ0oxwDF3BGKtDXcEc+T1b2N+teh/OJfpU0jr6\" crossorigin=\"anonymous\"></script>\n");
        o.push_str("<script defer src=\"https://cdn.jsdelivr.net/npm/katex@0.16.22/dist/contrib/auto-render.min.js\" integrity=\"sha384-hCXGrW6PitJEwbkoStFjeJxv+fSOOQKOPbJxSfM6G5sWZjAyWhXiTIIAmQqnlLlh\" crossorigin=\"anonymous\" onload=\"renderMathInElement(document.body, {delimiters: [{left: '\\\\[', right: '\\\\]', display: true}, {left: '\\\\(', right: '\\\\)', display: false}]});\"></script>\n");
    }
    o.push_str("</body>\n</html>\n");
    o
}

/// Whether a link leaves the site: it opens in a new tab, with an arrow.
fn external(href: &str) -> bool {
    let l = href.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

/// The hero: the picture, the headline (its first line ending at `line_break_after`, then the
/// typed words, the last of them in the HTML), the bio and the link buttons.
pub fn hero(h: &Hero) -> String {
    let mut head = match h.lines() {
        Some((first, rest)) => format!(
            "<span class=\"l1\">{}</span><br class=\"l1br\">{}",
            esc(first),
            esc(rest)
        ),
        None => esc(&h.headline),
    };
    if let Some(last) = h.typed.last() {
        let words = serde_json::Value::from(h.typed.clone()).to_string();
        let _ = write!(
            head,
            " <em class=\"typed\" data-typed=\"{}\">{}</em><span class=\"caret\"></span>",
            esc(&words),
            esc(last.trim())
        );
    }
    let bio = h
        .bio
        .as_deref()
        .map(|b| format!("\n<div class=\"ed-bio\">{}</div>", markdown::render_safe(b)))
        .unwrap_or_default();
    let mut links = String::new();
    if !h.links.is_empty() {
        links.push_str("\n<nav class=\"contact\" aria-label=\"Elsewhere\">");
        for l in &h.links {
            if external(&l.href) {
                let _ = write!(
                    links,
                    "<a class=\"cbtn\" href=\"{}\" target=\"_blank\" rel=\"noopener\"><span class=\"v\">{}</span><span class=\"k\" aria-hidden=\"true\">↗</span></a>",
                    esc(&l.href),
                    esc(&l.title)
                );
            } else {
                let _ = write!(
                    links,
                    "<a class=\"cbtn\" href=\"{}\"><span class=\"v\">{}</span></a>",
                    esc(&l.href),
                    esc(&l.title)
                );
            }
        }
        links.push_str("</nav>");
    }
    format!(
        "<div class=\"mast\"><div class=\"wrap\">\n<header class=\"ed\">\n<img class=\"ed-pic\" src=\"{}\" alt=\"{}\" width=\"84\" height=\"84\">\n<h1 class=\"ed-head\" aria-label=\"{}\"><span aria-hidden=\"true\">{head}</span></h1>{bio}{links}\n</header>\n</div></div>",
        esc(&h.image),
        esc(&h.image_alt),
        esc(&h.sentence())
    )
}

/// One key of the switch row: a label for a fixed track, a switch (that the timeline's script
/// enables) for the others.
fn key(track: &tl::Track) -> String {
    let (id, c, l) = (esc(&track.id), track.colour.name(), esc(&track.label));
    match track.toggle {
        Toggle::Fixed => format!(
            "<span class=\"tl-key fixed tl-c-{c}\" data-track=\"{id}\" data-colour=\"{c}\" title=\"Always shown\">{l}</span>"
        ),
        t => format!(
            "<button type=\"button\" class=\"tl-key tl-c-{c}\" data-track=\"{id}\" data-colour=\"{c}\" aria-pressed=\"{}\" disabled>{l}</button>",
            t.shown()
        ),
    }
}

/// The "Show on the timeline" row: the side tracks over the side columns, a short stretch of
/// spine, the events tracks at the right edge. Empty for a timeline of one fixed track (nothing
/// to name or switch). `--lside` is where the spine starts before the script measures it: each
/// shown side column at its default width, and the gaps.
pub fn layers(t: &Timeline) -> String {
    if t.tracks.len() < 2 && t.tracks.iter().all(|t| t.toggle == Toggle::Fixed) {
        return String::new();
    }
    fn side_column(track: &tl::Track) -> Option<&str> {
        match &track.items {
            Items::Groups(_) => Some(track.id.as_str()),
            Items::Spans { inside: None, .. } => Some(track.id.as_str()),
            Items::Spans {
                inside: Some(parent),
                ..
            } => Some(parent.as_str()),
            Items::Events(_) => None,
        }
    }
    let mut columns: Vec<(&str, bool)> = Vec::new();
    for track in &t.tracks {
        if let Some(col) = side_column(track) {
            match columns.iter_mut().find(|(c, _)| *c == col) {
                Some(c) => c.1 |= track.toggle.shown(),
                None => columns.push((col, track.toggle.shown())),
            }
        }
    }
    let shown = columns.iter().filter(|(_, s)| *s).count();
    let mut side = String::new();
    let mut events = String::new();
    for track in &t.tracks {
        if matches!(track.items, Items::Events(_)) {
            events.push_str(&key(track));
        } else {
            side.push_str(&key(track));
        }
    }
    format!(
        "<div class=\"layers\" role=\"group\" aria-labelledby=\"layers-lbl\" style=\"--lside:calc({shown} * 14rem + {} * 12px)\"><span class=\"lbl\" id=\"layers-lbl\">Show on the timeline</span><span class=\"lgrp\">{side}</span><span class=\"lspine\" aria-hidden=\"true\"></span><span class=\"lev\">{events}</span></div>",
        columns.len()
    )
}

/// The home page: the hero, then the timeline (or a line saying there is nothing yet).
pub fn index(site: &Site, hero_: &Hero, timeline: Option<&Timeline>) -> String {
    let s = &site.settings;
    let home = format!("{}/", site.base_url);
    let person = format!("{}/#person", site.base_url);
    let alternate = if s.alternate_names.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = s.alternate_names.iter().map(|n| json(n)).collect();
        format!(",\n  \"alternateName\": [{}]", names.join(", "))
    };
    let same_as: Vec<String> = hero_
        .links
        .iter()
        .filter(|l| external(&l.href))
        .map(|l| json(&l.href))
        .collect();
    let extra_head = format!(
        "<script type=\"application/ld+json\">\n{{\n  \"@context\": \"https://schema.org\",\n  \"@type\": \"WebSite\",\n  \"name\": {},\n  \"url\": {},\n  \"description\": {},\n  \"author\": {{ \"@id\": {} }}\n}}\n</script>\n<script type=\"application/ld+json\">\n{{\n  \"@context\": \"https://schema.org\",\n  \"@type\": \"Person\",\n  \"@id\": {},\n  \"name\": {},\n  \"url\": {},\n  \"image\": {},\n  \"sameAs\": [{}]{alternate}\n}}\n</script>\n",
        json(&s.title),
        json(&home),
        json(&s.description),
        json(&person),
        json(&person),
        json(s.author()),
        json(&home),
        json(&abs(site, &hero_.image)),
        same_as.join(", ")
    );
    let body = match timeline {
        Some(t) => {
            let fragment = tl::render_fragment_with_key(t, &layers(t));
            format!("<div class=\"wrap home-tl\">{}</div>", fragment.html)
        }
        None => "<div class=\"wrap\"><p class=\"empty\">Nothing here yet.</p></div>".into(),
    };
    frame(
        site,
        &Page {
            kind: "home",
            title: format!("{} — {}", s.title, s.description),
            description: s.description.clone(),
            canonical: home,
            og_type: "website",
            image: s.social_preview.as_deref().map(|p| abs(site, p)),
            extra_head,
            content: format!("{}\n{body}", hero(hero_)),
        },
    )
}

/// `10 September 2026`.
fn long(d: &Date) -> String {
    let (y, m, day, ..) = d.ymdhms;
    format!("{day} {} {y}", MONTHS[usize::from(m) - 1])
}

/// The breadcrumb back home.
fn crumbs(last: &str) -> String {
    format!(
        "<nav class=\"crumbs\" aria-label=\"Breadcrumb\"><a href=\"/\">Home</a><span class=\"sep\" aria-hidden=\"true\">/</span><span>{}</span></nav>",
        esc(last)
    )
}

/// The byline's author, linked to the author page (else home), with the hero's picture.
fn byline(site: &Site, hero_: &Hero) -> String {
    let page = site.settings.author_page.as_deref().unwrap_or("/");
    format!(
        "<img class=\"mark\" src=\"{}\" alt=\"\" width=\"20\" height=\"20\"><span>By <a class=\"p-author h-card\" href=\"{}\">{}</a></span>",
        esc(&hero_.image),
        esc(page),
        esc(site.settings.author())
    )
}

/// A post, with links to the newer and older ones.
pub fn post(site: &Site, hero_: &Hero, i: usize) -> String {
    let e = &site.posts[i];
    let s = &site.settings;
    let permalink = abs(site, &e.path);
    let description = e
        .description
        .clone()
        .unwrap_or_else(|| s.description.clone());
    let image = e
        .og_image
        .as_deref()
        .or(s.social_preview.as_deref())
        .map(|p| abs(site, p));
    let iso = |d: Option<&Date>| d.map(Date::iso).unwrap_or_default();
    let published = iso(e.date.as_ref());
    let modified = iso(e.updated.as_ref().or(e.date.as_ref()));
    let author = json(s.author());
    let home = json(&format!("{}/", site.base_url));
    let extra_head = format!(
        "<meta property=\"article:published_time\" content=\"{}\">\n<meta property=\"article:modified_time\" content=\"{}\">\n<script type=\"application/ld+json\">\n{{\n  \"@context\": \"https://schema.org\",\n  \"@type\": \"BlogPosting\",\n  \"headline\": {},\n  \"description\": {},\n  \"datePublished\": {},\n  \"dateModified\": {},\n  \"url\": {},\n  \"mainEntityOfPage\": {},{}\n  \"author\": {{ \"@type\": \"Person\", \"name\": {author}, \"url\": {home} }}\n}}\n</script>\n",
        esc(&published),
        esc(&modified),
        json(&e.title),
        json(&description),
        json(&published),
        json(&modified),
        json(&permalink),
        json(&permalink),
        image
            .as_ref()
            .map(|i| format!("\n  \"image\": {},", json(i)))
            .unwrap_or_default()
    );
    let year = e
        .date
        .as_ref()
        .map(|d| d.year().to_string())
        .unwrap_or_default();
    let date = e
        .date
        .as_ref()
        .map(|d| {
            format!(
                "<span class=\"sep\" aria-hidden=\"true\">·</span><time class=\"dt-published\" datetime=\"{}\">{}</time>",
                esc(&published),
                esc(&long(d))
            )
        })
        .unwrap_or_default();
    let mut foot = String::from("<div class=\"actions\">");
    if site.features.feed {
        let _ = write!(
            foot,
            "<a class=\"btn btn-primary\" href=\"/posts/posts_feed.xml\">{}</a>",
            esc(&s.labels.subscribe)
        );
    }
    let _ = write!(
        foot,
        "<a class=\"btn\" href=\"/\">{}</a></div>",
        esc(&s.labels.back)
    );
    if site.features.tags && !e.tags.is_empty() {
        foot.push_str("<div class=\"tags\">");
        for t in &e.tags {
            let _ = write!(
                foot,
                "<a href=\"/tags/{}/\">#{}</a>",
                markdown::slugify(t),
                esc(t)
            );
        }
        foot.push_str("</div>");
    }
    let near = |j: Option<usize>, word: &str, class: &str| match j.and_then(|j| site.posts.get(j)) {
        Some(p) => format!(
            "<a class=\"{class}\" href=\"{}\"><span class=\"label\">{word}</span><span class=\"t\">{}</span></a>",
            esc(&p.path),
            esc(&p.title)
        ),
        None => "<span></span>".into(),
    };
    let _ = write!(
        foot,
        "<nav class=\"near\" aria-label=\"More posts\">{}{}</nav>",
        near(i.checked_sub(1), "Newer", "l"),
        near(Some(i + 1), "Older", "r")
    );
    let content = format!(
        "<div class=\"wrap\">\n{}\n<article class=\"h-entry\">\n<header class=\"post-head\"><h1 class=\"p-name\">{}</h1><div class=\"byline\">{}{date}</div></header>\n<div class=\"prose e-content\">\n{}\n</div>\n<footer class=\"post-foot\">{foot}</footer>\n</article>\n</div>",
        crumbs(&year),
        esc(&e.title),
        byline(site, hero_),
        e.html
    );
    frame(
        site,
        &Page {
            kind: "post",
            title: format!("{} - {}", e.title, s.title),
            description,
            canonical: permalink,
            og_type: "article",
            image,
            extra_head,
            content,
        },
    )
}

/// A page of `content/pages/`.
pub fn page(site: &Site, e: &Entry) -> String {
    let s = &site.settings;
    let content = format!(
        "<div class=\"wrap\">\n{}\n<article>\n<header class=\"post-head\"><h1>{}</h1></header>\n<div class=\"prose e-content\">\n{}\n</div>\n<footer class=\"post-foot\"><div class=\"actions\"><a class=\"btn\" href=\"/\">{}</a></div></footer>\n</article>\n</div>",
        crumbs(&e.title),
        esc(&e.title),
        e.html,
        esc(&s.labels.back)
    );
    frame(
        site,
        &Page {
            kind: "page",
            title: format!("{} - {}", e.title, s.title),
            description: e
                .description
                .clone()
                .unwrap_or_else(|| s.description.clone()),
            canonical: abs(site, &e.path),
            og_type: "website",
            image: e
                .og_image
                .as_deref()
                .or(s.social_preview.as_deref())
                .map(|p| abs(site, p)),
            extra_head: String::new(),
            content,
        },
    )
}

/// A list of posts, newest first: date and title.
fn post_list(posts: &[&Entry]) -> String {
    let mut o = String::from("<ul class=\"plist\">");
    for p in posts {
        let (iso, short) = p
            .date
            .as_ref()
            .map(|d| (d.iso(), d.ymd()))
            .unwrap_or_default();
        let _ = write!(
            o,
            "<li><time datetime=\"{}\">{}</time><a href=\"{}\">{}</a></li>",
            esc(&iso),
            esc(&short),
            esc(&p.path),
            esc(&p.title)
        );
    }
    o.push_str("</ul>");
    o
}

/// The list of tags.
pub fn tags(site: &Site) -> String {
    let mut items = String::from("<ul class=\"plist\">");
    for t in &site.tags {
        let _ = write!(
            items,
            "<li><span class=\"n\">{}</span><a href=\"/tags/{}/\">{}</a></li>",
            t.posts.len(),
            t.slug,
            esc(&t.name)
        );
    }
    items.push_str("</ul>");
    frame(
        site,
        &Page {
            kind: "page",
            title: format!("Tags - {}", site.settings.title),
            description: "Browse posts by topic.".into(),
            canonical: abs(site, "/tags/"),
            og_type: "website",
            image: None,
            extra_head: String::new(),
            content: format!(
                "<div class=\"wrap\">\n{}\n<header class=\"post-head\"><h1>Tags</h1></header>\n<div class=\"prose\">{items}</div>\n</div>",
                crumbs("Tags")
            ),
        },
    )
}

/// One tag's posts.
pub fn tag(site: &Site, t: &Tag) -> String {
    let posts: Vec<&Entry> = t.posts.iter().filter_map(|i| site.posts.get(*i)).collect();
    frame(
        site,
        &Page {
            kind: "page",
            title: format!("{} - {}", t.name, site.settings.title),
            description: format!("Posts tagged \"{}\".", t.name),
            canonical: abs(site, &format!("/tags/{}/", t.slug)),
            og_type: "website",
            image: None,
            extra_head: String::new(),
            content: format!(
                "<div class=\"wrap\">\n<nav class=\"crumbs\" aria-label=\"Breadcrumb\"><a href=\"/\">Home</a><span class=\"sep\" aria-hidden=\"true\">/</span><a href=\"/tags/\">Tags</a><span class=\"sep\" aria-hidden=\"true\">/</span><span>{}</span></nav>\n<header class=\"post-head\"><h1>{}</h1></header>\n<div class=\"prose\">{}</div>\n</div>",
                esc(&t.name),
                esc(&t.name),
                post_list(&posts)
            ),
        },
    )
}

/// Every generated file but the template's own: site path (no leading slash) to body and
/// content type.
pub fn files(
    site: &Site,
    hero_: &Hero,
    timeline: Option<&Timeline>,
) -> BTreeMap<String, (Vec<u8>, &'static str)> {
    let html = "text/html; charset=utf-8";
    let file_of = |path: &str| format!("{}index.html", path.trim_start_matches('/'));
    let mut out: BTreeMap<String, (String, &'static str)> = BTreeMap::new();
    out.insert("index.html".into(), (index(site, hero_, timeline), html));
    for (i, e) in site.posts.iter().enumerate() {
        out.insert(file_of(&e.path), (post(site, hero_, i), html));
    }
    for e in &site.pages {
        out.insert(file_of(&e.path), (page(site, e), html));
    }
    for e in site.posts.iter().chain(&site.pages) {
        for a in &e.aliases {
            out.insert(
                file_of(&alias_path(a)),
                (pages::rendered_alias(site, &e.path), html),
            );
        }
    }
    out.insert("tags/index.html".into(), (tags(site), html));
    for t in &site.tags {
        out.insert(format!("tags/{}/index.html", t.slug), (tag(site, t), html));
    }
    out.insert("404.html".into(), (pages::not_found(), html));
    out.insert(
        "posts/posts_feed.xml".into(),
        (
            feeds::atom(site).replace("pigeon blog@1</generator>", "pigeon blog@2</generator>"),
            "application/atom+xml; charset=utf-8",
        ),
    );
    out.insert(
        "sitemap.xml".into(),
        (feeds::sitemap(site), "application/xml; charset=utf-8"),
    );
    out.insert(
        "robots.txt".into(),
        (feeds::robots(site), "text/plain; charset=utf-8"),
    );
    out.insert(
        "manifest.json".into(),
        (feeds::manifest(site), "application/json"),
    );
    out.into_iter()
        .map(|(k, (body, kind))| (k, (body.into_bytes(), kind)))
        .collect()
}
