//! Template dispatch: which template renders a repository, chosen by the prefix of
//! `.pigeon/site.toml`'s `template` (`blog@1` and `blog@2` are [`Template::Blog`], `landing@1` is
//! [`Template::Landing`], `timeline@1` is [`Template::Timeline`], `branding@1` is
//! [`Template::Branding`], `fly@1` is [`Template::Fly`]), and one rendering path for all, used
//! by `site_render` and `site_deploy`. Each template is its own crate ([`pigeon_blog`],
//! [`pigeon_landing`], [`pigeon_timeline`], [`pigeon_branding`], which carries both `branding`
//! and `fly`) with its own versions, pin and renderer digest.
//!
//! Anything that does not name `landing@…`, `timeline@…`, `branding@…` or `fly@…` goes to the blog
//! renderer exactly as before, so a blog site, and every problem the blog renderer reports, is
//! unchanged.
//!
//! The home instance's apex site renders through [`home_release`], from `landing@1` or
//! `branding@1`, whichever its record names.
//!
//! Pure, and free of `crate::` paths, so the smoke suite compiles this file natively.

#[path = "mount.rs"]
mod mount;

use std::collections::{BTreeMap, BTreeSet};

/// A template this build can render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    /// `blog@N`: [`pigeon_blog`].
    Blog,
    /// `landing@N`: [`pigeon_landing`].
    Landing,
    /// `timeline@N`: [`pigeon_timeline`].
    Timeline,
    /// `branding@N`: [`pigeon_branding`] (deprecated in favour of `fly@N`).
    Branding,
    /// `fly@N`: [`pigeon_branding`]'s `fly` family.
    Fly,
}

impl Template {
    /// The template's name before the `@`, which is also its version component and the key of
    /// its pin in an instance's record.
    pub fn component(self) -> &'static str {
        match self {
            Template::Blog => "blog",
            Template::Landing => "landing",
            Template::Timeline => "timeline",
            Template::Branding => "branding",
            Template::Fly => "fly",
        }
    }

    /// The template `site_toml` names. Only a `template` starting `landing@` is the landing,
    /// only one starting `timeline@` the timeline, only one starting `branding@` the
    /// branding page and only one starting `fly@` the fly page; everything else, an unreadable file included, is the blog, which reports
    /// its own problems.
    pub fn of(site_toml: &str) -> Template {
        let named = toml::from_str::<toml::Table>(site_toml)
            .ok()
            .and_then(|t| t.get("template")?.as_str().map(str::to_string));
        match named.as_deref().and_then(|n| n.split_once('@')) {
            Some(("landing", _)) => Template::Landing,
            Some(("timeline", _)) => Template::Timeline,
            Some(("branding", _)) => Template::Branding,
            Some(("fly", _)) => Template::Fly,
            _ => Template::Blog,
        }
    }

    /// The template's renderer digest: sha256 over its renderer's sources.
    pub fn renderer_digest(self) -> String {
        match self {
            Template::Blog => pigeon_blog::renderer_digest(),
            Template::Landing => pigeon_landing::renderer_digest(),
            Template::Timeline => pigeon_timeline::renderer_digest(),
            Template::Branding | Template::Fly => pigeon_branding::renderer_digest(),
        }
    }
}

/// A repository's files the renderers read, whichever template it names.
#[derive(Clone, Debug, Default)]
pub struct Parts {
    /// `.pigeon/site.toml`.
    pub site_toml: String,
    /// `content/posts/*.md` (blog): file name and text.
    pub posts: Vec<(String, String)>,
    /// `content/pages/*.md`: file name and text.
    pub pages: Vec<(String, String)>,
    /// `content/index.toml` (landing, branding, fly).
    pub index: Option<String>,
    /// `content/timeline.toml` (timeline; blog@2's optional tracks beside its posts).
    pub timeline: Option<String>,
    /// Every path under `static/`, relative to it.
    pub statics: BTreeSet<String>,
    /// Where the site is canonically served, without a trailing slash.
    pub base_url: String,
    /// The deployed commit, short, for the footer.
    pub commit: String,
    /// The commit's year, for the footer.
    pub commit_year: u16,
}

/// A rendered site, whichever template rendered it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rendered {
    /// Which template.
    pub kind: Template,
    /// Generated files by site path without a leading slash: bytes and content type.
    pub files: BTreeMap<String, (Vec<u8>, &'static str)>,
    /// Paths under `static/` to serve as they are, at the same path.
    pub statics: Vec<String>,
    /// The selected template's name, such as `blog@1`.
    pub template: &'static str,
    /// The selected template's exact version.
    pub version: &'static str,
    /// The template's digest.
    pub digest: String,
    /// The renderer's digest.
    pub renderer_digest: String,
}

/// Something wrong with the repository, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The repository path.
    pub file: String,
    /// What is wrong and how to fix it.
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.file, self.message)
    }
}

/// Renders `parts` with the template its `site.toml` names, at the newest carried version of
/// that template's major that `allows(template, version)` accepts.
pub fn render(
    parts: &Parts,
    allows: &dyn Fn(Template, &str) -> bool,
) -> Result<Rendered, Vec<Problem>> {
    let kind = Template::of(&parts.site_toml);
    let outcome: Result<Rendered, Vec<Problem>> = match kind {
        Template::Blog => {
            let input = pigeon_blog::Input {
                site_toml: parts.site_toml.clone(),
                posts: parts.posts.clone(),
                pages: parts.pages.clone(),
                timeline: parts.timeline.clone(),
                statics: parts.statics.clone(),
                base_url: parts.base_url.clone(),
                commit: parts.commit.clone(),
                commit_year: parts.commit_year,
            };
            pigeon_blog::render_pinned(&input, &|v| allows(kind, v))
                .map(|o| Rendered {
                    kind,
                    files: o.files,
                    statics: o.statics,
                    template: o.template,
                    version: o.version,
                    digest: o.digest,
                    renderer_digest: kind.renderer_digest(),
                })
                .map_err(|ps| {
                    ps.into_iter()
                        .map(|p| Problem {
                            file: p.file,
                            message: p.message,
                        })
                        .collect()
                })
        }
        Template::Landing => {
            let input = pigeon_landing::Input {
                site_toml: parts.site_toml.clone(),
                index: parts.index.clone(),
                pages: parts.pages.clone(),
                statics: parts.statics.clone(),
                commit: parts.commit.clone(),
            };
            pigeon_landing::render_pinned(&input, &|v| allows(kind, v))
                .map(|o| Rendered {
                    kind,
                    files: o.files,
                    statics: o.statics,
                    template: o.template,
                    version: o.version,
                    digest: o.digest,
                    renderer_digest: kind.renderer_digest(),
                })
                .map_err(|ps| {
                    ps.into_iter()
                        .map(|p| Problem {
                            file: p.file,
                            message: p.message,
                        })
                        .collect()
                })
        }
        Template::Timeline => {
            let input = pigeon_timeline::Input {
                site_toml: parts.site_toml.clone(),
                timeline: parts.timeline.clone(),
                statics: parts.statics.clone(),
                base_url: parts.base_url.clone(),
                commit: parts.commit.clone(),
            };
            pigeon_timeline::render_pinned(&input, &|v| allows(kind, v))
                .map(|o| Rendered {
                    kind,
                    files: o.files,
                    statics: o.statics,
                    template: o.template,
                    version: o.version,
                    digest: o.digest,
                    renderer_digest: kind.renderer_digest(),
                })
                .map_err(|ps| {
                    ps.into_iter()
                        .map(|p| Problem {
                            // The line, when known, leads the message: `line 12: …`.
                            message: match p.line {
                                Some(l) => format!("line {l}: {}", p.message),
                                None => p.message,
                            },
                            file: p.file,
                        })
                        .collect()
                })
        }
        Template::Branding | Template::Fly => {
            let input = pigeon_branding::Input {
                site_toml: parts.site_toml.clone(),
                index: parts.index.clone(),
                statics: parts.statics.clone(),
                commit: parts.commit.clone(),
            };
            pigeon_branding::render_pinned(&input, &|v| allows(kind, v))
                .map(|o| Rendered {
                    kind,
                    files: o.files,
                    statics: o.statics,
                    template: o.template,
                    version: o.version,
                    digest: o.digest,
                    renderer_digest: kind.renderer_digest(),
                })
                .map_err(|ps| {
                    ps.into_iter()
                        .map(|p| Problem {
                            // The line, when known, leads the message: `line 12: …`.
                            message: match p.line {
                                Some(l) => format!("line {l}: {}", p.message),
                                None => p.message,
                            },
                            file: p.file,
                        })
                        .collect()
                })
        }
    };
    let mut rendered = outcome?;
    mount::apply(&mut rendered, &parts.base_url).map_err(|problem| vec![problem])?;
    Ok(rendered)
}

/// A repository's files sorted by the template its `.pigeon/site.toml` names.
#[derive(Debug, Default)]
pub struct Split {
    /// Whether the repository has a `.pigeon/site.toml`.
    pub has_site_toml: bool,
    /// What the renderer reads, without the deploy's fields (base URL, commit, year).
    pub parts: Parts,
    /// The static files with their bytes, for the deploy to copy as they are.
    pub statics: Vec<(String, Vec<u8>)>,
}

/// Read a mounted site's template and static files relative to its approved directory.
pub fn split_at(files: Vec<(String, Vec<u8>)>, directory: &str) -> Result<Split, String> {
    let prefix = format!("{directory}/");
    split(
        files
            .into_iter()
            .filter_map(|(name, bytes)| {
                let relative = name.strip_prefix(&prefix)?;
                Some((relative.to_owned(), bytes))
            })
            .collect(),
    )
}

/// A repository's files (paths relative to its root) sorted by the template its
/// `.pigeon/site.toml` names. An error when a file the template reads is not UTF-8 text.
pub fn split(files: Vec<(String, Vec<u8>)>) -> Result<Split, String> {
    let named = files
        .iter()
        .find(|(p, _)| p == ".pigeon/site.toml")
        .and_then(|(_, b)| std::str::from_utf8(b).ok())
        .map_or(Template::Blog, Template::of);
    Ok(match named {
        Template::Blog => {
            let s = pigeon_blog::repo::split(files)?;
            let parts = Parts {
                site_toml: s.site_toml.clone().unwrap_or_default(),
                posts: s.posts,
                pages: s.pages,
                timeline: s.timeline,
                statics: s.statics.iter().map(|(p, _)| p.clone()).collect(),
                ..Parts::default()
            };
            Split {
                has_site_toml: s.site_toml.is_some(),
                parts,
                statics: s.statics,
            }
        }
        Template::Landing => {
            let s = pigeon_landing::repo::split(files)?;
            let parts = Parts {
                site_toml: s.site_toml.clone().unwrap_or_default(),
                index: s.index,
                pages: s.pages,
                statics: s.statics.iter().map(|(p, _)| p.clone()).collect(),
                ..Parts::default()
            };
            Split {
                has_site_toml: s.site_toml.is_some(),
                parts,
                statics: s.statics,
            }
        }
        Template::Branding | Template::Fly => {
            let s = pigeon_branding::repo::split(files)?;
            let parts = Parts {
                site_toml: s.site_toml.clone().unwrap_or_default(),
                index: s.index,
                statics: s.statics.iter().map(|(p, _)| p.clone()).collect(),
                ..Parts::default()
            };
            Split {
                has_site_toml: s.site_toml.is_some(),
                parts,
                statics: s.statics,
            }
        }
        Template::Timeline => {
            let s = pigeon_timeline::repo::split(files)?;
            let parts = Parts {
                site_toml: s.site_toml.clone().unwrap_or_default(),
                timeline: s.timeline,
                statics: s.statics.iter().map(|(p, _)| p.clone()).collect(),
                ..Parts::default()
            };
            Split {
                has_site_toml: s.site_toml.is_some(),
                parts,
                statics: s.statics,
            }
        }
    })
}

/// A release rendered from a content root, ready to stage: each file's site path, bytes and
/// content type (the template's files, then `static/`'s), and what rendered it.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub files: Vec<(String, Vec<u8>, String)>,
    pub template: &'static str,
    pub version: &'static str,
    pub digest: String,
    pub renderer_digest: String,
}

/// The templates the home instance's apex may be built from: the landing page and the
/// branding page, both script-free (docs/plans/platform-self-hosting.md, docs/plans/branding.md).
pub const HOME_TEMPLATES: [&str; 2] = [pigeon_landing::TEMPLATE, pigeon_branding::TEMPLATE];

/// Renders a content root's `files` (paths relative to it) at `commit` as a release of one of
/// [`HOME_TEMPLATES`], at the newest carried version `allows` accepts: the home instance's site
/// (docs/plans/platform-self-hosting.md, L3). When `expected` is set (the template the
/// instance's record names), `site.toml` must name exactly it. Anything else, a blog among it,
/// is a problem, never a release.
pub fn home_release(
    files: Vec<(String, Vec<u8>)>,
    commit: &str,
    expected: Option<&str>,
    allows: &dyn Fn(&str) -> bool,
) -> Result<Release, Vec<String>> {
    let s = split(files).map_err(|e| vec![e])?;
    if !s.has_site_toml {
        return Err(vec![
            ".pigeon/site.toml: the content root has none; the site is built from it".into(),
        ]);
    }
    let kind = Template::of(&s.parts.site_toml);
    let named = toml::from_str::<toml::Table>(&s.parts.site_toml)
        .ok()
        .and_then(|t| t.get("template")?.as_str().map(str::to_string))
        .unwrap_or_default();
    if !matches!(kind, Template::Landing | Template::Branding) {
        return Err(vec![format!(
            ".pigeon/site.toml: only {} is published here; set template to one of them",
            HOME_TEMPLATES.join(" or ")
        )]);
    }
    if let Some(expected) = expected
        && named != expected
    {
        return Err(vec![format!(
            ".pigeon/site.toml: the instance's record builds this site from {expected}, and template is \"{named}\"; change one to match the other"
        )]);
    }
    let parts = Parts {
        commit: commit.chars().take(7).collect(),
        ..s.parts
    };
    let out = render(&parts, &|template, v| template == kind && allows(v))
        .map_err(|ps| ps.iter().map(ToString::to_string).collect::<Vec<_>>())?;
    let mut files: Vec<(String, Vec<u8>, String)> = out
        .files
        .into_iter()
        .map(|(path, (bytes, ctype))| (path, bytes, ctype.to_string()))
        .collect();
    for (path, bytes) in s.statics {
        let ctype = pigeon_core::r2::content_type(&path).to_string();
        files.push((path, bytes, ctype));
    }
    Ok(Release {
        files,
        template: out.template,
        version: out.version,
        digest: out.digest,
        renderer_digest: out.renderer_digest,
    })
}

/// The private call core makes to render the home instance's release: never in the manifest,
/// so no person or agent calls it, and signed with the instance's context.
pub const BUILD_TOOL: &str = "site_build";

/// [`BUILD_TOOL`]'s answer to `args` (`files`: `[path, base64url]` pairs relative to the content
/// root, `commit`, the `template` the record names when it names one, and the record's pin on
/// that template when it holds one): `{"built": true, …, files:
/// [[path, base64url, content type]]}`, or `{"built": false, "problems": […]}`. Nothing is read
/// or written; an argument that is not as described is an error.
pub fn site_build(args: &serde_json::Value) -> Result<serde_json::Value, String> {
    use pigeon_core::versions::{Requirement, Version};
    use pigeon_core::webauthn::{b64url, unb64url};
    let commit = args["commit"]
        .as_str()
        .filter(|c| !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("`commit` must be the commit's id")?;
    let pin = match &args["pin"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(p) => {
            Some(Requirement::parse(p).map_err(|e| format!("the template pin `{p}`: {e}"))?)
        }
        _ => return Err("`pin` must be a version requirement".into()),
    };
    let expected = match &args["template"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(t) if HOME_TEMPLATES.contains(&t.as_str()) => Some(t.as_str()),
        _ => {
            return Err(format!(
                "`template` must be one of {}",
                HOME_TEMPLATES.join(", ")
            ));
        }
    };
    let mut files = Vec::new();
    for pair in args["files"].as_array().ok_or("`files` is required")? {
        let (Some(path), Some(body)) = (pair[0].as_str(), pair[1].as_str()) else {
            return Err("each file is a [path, base64url] pair".into());
        };
        let bytes = unb64url(body).map_err(|e| format!("{path}: {e}"))?;
        files.push((path.to_string(), bytes));
    }
    let allows = |v: &str| {
        pin.as_ref()
            .is_none_or(|r| Version::parse(v).is_ok_and(|v| r.matches(&v)))
    };
    Ok(match home_release(files, commit, expected, &allows) {
        Ok(r) => serde_json::json!({
            "built": true,
            "template": r.template,
            "template_version": r.version,
            "template_digest": r.digest,
            "renderer_digest": r.renderer_digest,
            "files": r
                .files
                .iter()
                .map(|(p, b, c)| serde_json::json!([p, b64url(b), c]))
                .collect::<Vec<_>>(),
        }),
        Err(problems) => serde_json::json!({ "built": false, "problems": problems }),
    })
}
