//! `.pigeon/site.toml` for `branding`: the template, the site's name and description, and the
//! footer (a line, an optional second line it switches to when pressed, and an optional link).
//! Unknown keys are refused, with their line.

use serde::Deserialize;

use super::{FLY_TEMPLATE, Family, Problem, TEMPLATE, safe_link, toml_problem};

pub(crate) const FILE: &str = ".pigeon/site.toml";

/// The file as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    template: String,
    site: Written,
    #[serde(default)]
    footer: Option<Footer>,
}

/// `[site]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    title: String,
    description: String,
}

/// The settings.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The site's name: the page's `<title>` and the 404 page's suffix.
    pub title: String,
    /// The meta description.
    pub description: String,
    /// The footer, if any.
    pub footer: Option<Footer>,
}

/// The footer.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Footer {
    /// The line, such as a copyright.
    pub text: String,
    /// A second wording the line switches to when pressed, and back; none when unset.
    #[serde(default)]
    pub alternate: Option<String>,
    /// A link after the line.
    #[serde(default)]
    pub link: Option<Link>,
}

/// A link: its text and where it goes.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    /// The text.
    pub title: String,
    /// A site path, a fragment, or an `http(s)` or `mailto` URL.
    pub url: String,
}

/// Parses `site.toml`: the settings, and the family and major version its `template` names
/// (`branding@1`, `fly@1`), or `None` with the problems recorded.
pub fn parse(text: &str, problems: &mut Vec<Problem>) -> Option<(Settings, Family, u64)> {
    let file: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            problems.push(toml_problem(FILE, text, &e));
            return None;
        }
    };
    let mut problem = |message: String| {
        problems.push(Problem {
            file: FILE.into(),
            line: None,
            message,
        })
    };
    let named = file
        .template
        .split_once('@')
        .and_then(|(prefix, v)| Some((Family::of(prefix)?, v.parse::<u64>().ok()?)));
    let Some((family, major)) = named else {
        problem(format!(
            "`template = \"{}\"` is not a branding template; name {TEMPLATE} or {FLY_TEMPLATE}",
            file.template
        ));
        return None;
    };
    let mut ok = true;
    if file.site.title.trim().is_empty() {
        problem("`title` is empty".into());
        ok = false;
    }
    if let Some(f) = &file.footer {
        if f.text.trim().is_empty() {
            problem("[footer] `text` is empty".into());
            ok = false;
        }
        if let Some(l) = &f.link
            && !safe_link(&l.url)
        {
            problem(format!(
                "[footer] link `{}` goes to `{}`: use a site path, a #fragment, or an http(s) or mailto URL",
                l.title, l.url
            ));
            ok = false;
        }
    }
    ok.then_some({
        (
            Settings {
                title: file.site.title,
                description: file.site.description,
                footer: file.footer,
            },
            family,
            major,
        )
    })
}
