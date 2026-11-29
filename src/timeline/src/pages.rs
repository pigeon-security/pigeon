//! The site's files around the timeline: the page frame (head, top bar, footer), the home page,
//! the 404 page, `robots.txt` and `sitemap.xml`. Every text is escaped and every link was
//! checked when the settings were parsed.

use super::site::Settings;
use super::{CSS, CSS_PATH, JS, JS_PATH, PAGE_CSS, TIMELINE_CSS_PATH, esc, versioned};

/// What every page reads.
pub struct Site<'a> {
    pub settings: &'a Settings,
    /// Where the site is served, without a trailing slash.
    pub base_url: &'a str,
    /// The deployed commit, short, for the footer.
    pub commit: &'a str,
}

fn frame(site: &Site<'_>, title: &str, content: &str, script: bool) -> String {
    let s = site.settings;
    let links: String = s
        .links
        .iter()
        .map(|l| format!("<a href=\"{}\">{}</a>", esc(&l.link), esc(&l.title)))
        .collect();
    let stamp = if site.commit.is_empty() {
        "Local build".to_string()
    } else {
        esc(site.commit)
    };
    let page_css = versioned(CSS_PATH, PAGE_CSS.as_bytes());
    let (css, js) = if script {
        (
            format!(
                "\n<link rel=\"stylesheet\" href=\"{}\">",
                versioned(TIMELINE_CSS_PATH, CSS.as_bytes())
            ),
            format!(
                "\n<script src=\"{}\" defer></script>",
                versioned(JS_PATH, JS.as_bytes())
            ),
        )
    } else {
        (String::new(), String::new())
    };
    format!(
        r##"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="theme-color" content="#FFFFFF" media="(prefers-color-scheme: light)">
<meta name="theme-color" content="#141418" media="(prefers-color-scheme: dark)">
<meta name="description" content="{description}">
<title>{title}</title>
<link rel="icon" type="image/png" sizes="32x32" href="/favicon-32.png">
<link rel="apple-touch-icon" href="/apple-touch-icon.png">
<link rel="stylesheet" href="{page_css}">{css}{js}</head><body>
<a class="skip" href="#main">Skip to content</a>
<header class="top"><div class="wrap">
<a class="brand" href="/">{brand}</a>
</div></header>
<main id="main"><div class="wrap">{content}</div></main>
<footer class="foot"><div class="wrap">
<span>{stamp}</span>
<nav aria-label="Footer">{links}</nav>
</div></footer>
</body></html>"##,
        description = esc(&s.description),
        title = esc(title),
        brand = esc(&s.title),
    )
}

/// The home page: the title, the intro and the timeline.
pub fn index(site: &Site<'_>, fragment: &str) -> String {
    let s = site.settings;
    let intro = s
        .intro
        .as_ref()
        .map(|i| format!("<p class=\"tl-intro\">{}</p>", esc(i)))
        .unwrap_or_default();
    let content = format!(
        "<header class=\"tl-head\"><h1>{}</h1>{intro}</header>{fragment}",
        esc(&s.title)
    );
    frame(site, &s.title, &content, true)
}

/// The 404 page.
pub fn not_found(site: &Site<'_>) -> String {
    frame(
        site,
        &format!("Page not found · {}", site.settings.title),
        "<header class=\"tl-head\"><h1>Page not found</h1><p class=\"tl-intro\">Nothing is at this address. <a href=\"/\">See the timeline</a>.</p></header>",
        false,
    )
}

/// `robots.txt`: everything allowed, and the sitemap.
pub fn robots(site: &Site<'_>) -> String {
    format!(
        "User-agent: *\nAllow: /\n\nSitemap: {}/sitemap.xml\n",
        site.base_url
    )
}

/// `sitemap.xml`: the one page.
pub fn sitemap(site: &Site<'_>) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n    <url>\n        <loc>{}/</loc>\n    </url>\n</urlset>\n",
        esc(site.base_url)
    )
}
