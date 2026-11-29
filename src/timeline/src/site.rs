//! `.pigeon/site.toml` for `timeline`: the template, the site's name, description and an
//! optional intro under the title, and the footer's links. Unknown keys are refused.

use serde::Deserialize;

use super::{Problem, TEMPLATE, safe_link};

pub(crate) const FILE: &str = ".pigeon/site.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    template: String,
    site: Written,
    #[serde(default)]
    links: Vec<Link>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    title: String,
    description: String,
    #[serde(default)]
    intro: Option<String>,
}

/// The settings.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The site's name: the page's `<h1>` and `<title>`.
    pub title: String,
    /// The meta description.
    pub description: String,
    /// A paragraph under the title, plain text.
    pub intro: Option<String>,
    /// The footer's links, in order.
    pub links: Vec<Link>,
}

/// A link: its text and where it goes.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    /// The text.
    pub title: String,
    /// A site path, a fragment, or an `http(s)` or `mailto` URL.
    pub link: String,
}

/// Parses `site.toml`: the settings and the major version its `template` names, or `None`
/// with the problems recorded.
pub fn parse(text: &str, problems: &mut Vec<Problem>) -> Option<(Settings, u64)> {
    let mut problem = |line: Option<usize>, message: String| {
        problems.push(Problem {
            file: FILE.into(),
            line,
            message,
        })
    };
    let file: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            let line = e
                .span()
                .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            problem(line, e.message().trim().to_string());
            return None;
        }
    };
    let major = match file.template.split_once('@') {
        Some(("timeline", v)) => v.parse::<u64>().ok(),
        _ => None,
    };
    let Some(major) = major else {
        problem(
            None,
            format!(
                "`template = \"{}\"` is not a timeline template; name {TEMPLATE}",
                file.template
            ),
        );
        return None;
    };
    let mut ok = true;
    for (i, l) in file.links.iter().enumerate() {
        if !safe_link(&l.link) {
            // The title is left out: it may name a text the timeline redacts.
            problem(
                None,
                format!(
                    "[[links]] number {}: `link` `{}`: use a site path, a #fragment, or an http(s) or mailto URL",
                    i + 1,
                    l.link
                ),
            );
            ok = false;
        }
    }
    if file.site.title.trim().is_empty() {
        problem(None, "`title` is empty".into());
        ok = false;
    }
    if !ok {
        return None;
    }
    Some((
        Settings {
            title: file.site.title,
            description: file.site.description,
            intro: file.site.intro,
            links: file.links,
        },
        major,
    ))
}
