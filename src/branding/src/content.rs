//! The content: `content/index.toml`, the page as structured blocks: the hero (wordmark,
//! headline, typed words, intro, status and contact), the feature tiles and the numbered steps,
//! each with a small picture of a `kind` from a fixed set and that kind's few fields. Unknown
//! keys and kinds are refused, with their line, and so is anything the page cannot draw.

use serde::Deserialize;
use toml::Spanned;

use super::{Problem, line_of, toml_problem};

pub(crate) const INDEX: &str = "content/index.toml";

/// The page.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    /// The block at the top.
    pub hero: Hero,
    /// The feature tiles, if any.
    #[serde(default)]
    pub features: Option<Features>,
    /// The numbered steps, if any.
    #[serde(default)]
    pub steps: Option<Steps>,
}

/// The hero.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hero {
    /// Beside the mark, such as `pigeon`.
    pub wordmark: String,
    /// The headline's lines; the typed word follows the last one.
    pub lines: Vec<String>,
    /// The words typed after the last line, in an order shuffled per build.
    pub words: Vec<String>,
    /// The word always typed last, after the shuffled ones.
    #[serde(default)]
    pub last_word: Option<String>,
    /// The paragraphs under the headline. A newline in one is a line break on wide screens.
    #[serde(default)]
    pub intro: Vec<String>,
    /// The status pill, such as `In private testing`.
    #[serde(default)]
    pub status: Option<String>,
    /// The email button.
    #[serde(default)]
    pub contact: Option<Spanned<Contact>>,
}

impl Hero {
    /// Every typed word in the order written: the shuffled ones, then the last.
    pub fn all_words(&self) -> Vec<&str> {
        self.words
            .iter()
            .map(String::as_str)
            .chain(self.last_word.as_deref())
            .collect()
    }
}

/// The email button: its text, then the address in small type.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contact {
    /// The button's text, such as `Email to learn more`.
    pub label: String,
    /// The address.
    pub email: String,
    /// The subject the message starts with.
    #[serde(default)]
    pub subject: Option<String>,
}

/// The feature tiles: a label, a heading and the tiles, three to a row on wide screens.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Features {
    /// The small label above the heading.
    pub label: String,
    /// The heading.
    pub title: String,
    /// The tiles, in order.
    pub tiles: Vec<Spanned<Tile>>,
}

/// One tile: a picture, a heading and a sentence.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tile {
    /// The heading.
    pub title: String,
    /// The sentence.
    pub text: String,
    /// The picture.
    pub visual: TileVisual,
}

/// A tile's picture, by `kind`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TileVisual {
    /// Labelled lines merging into one line of dots.
    Merge {
        /// What the picture shows, for screen readers.
        label: String,
        /// The lines' labels, one to four.
        sources: Vec<String>,
        /// Under the merged line.
        caption: String,
    },
    /// A search field with a count, over counts by file type.
    Search {
        /// What is searched for.
        query: String,
        /// The count at the right of the field, such as `1,635 matches`.
        matches: String,
        /// One to six types with their counts.
        types: Vec<Count>,
    },
    /// Bars of amounts, the ones far above the rest drawn hot, with a note.
    Anomaly {
        /// What the picture shows, for screen readers.
        label: String,
        /// Two to twenty-four amounts, zero or more.
        values: Vec<f64>,
        /// Beside the highest bar, such as `6.5× usual`.
        note: String,
    },
    /// Money stepping between three lanes, part of it skimmed off.
    Layering {
        /// What the picture shows, for screen readers.
        label: String,
        /// The three lanes' names, top to bottom.
        lanes: Vec<String>,
        /// The amount at the start.
        from: String,
        /// The amount at the end.
        to: String,
        /// The amount skimmed off.
        skimmed: String,
    },
    /// Lines of a log: a time, what happened, and a status.
    Log {
        /// One to six entries.
        entries: Vec<LogEntry>,
    },
    /// The mark and a name over a row of chips.
    Vault {
        /// Beside the mark, such as `Your private space`.
        title: String,
        /// The chips.
        chips: Vec<String>,
    },
}

/// A label and its count.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Count {
    /// Such as `PDF`.
    pub label: String,
    /// Such as `428`.
    pub count: String,
}

/// One log line.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogEntry {
    /// Such as `09:12`.
    pub time: String,
    /// What happened.
    pub text: String,
    /// At the right, such as `Completed`.
    pub status: String,
    /// Whether the status is drawn as done (green) rather than notable (the accent).
    #[serde(default)]
    pub done: bool,
}

/// The numbered steps: a label, a heading, and the steps.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Steps {
    /// The small label above the heading.
    pub label: String,
    /// The heading.
    pub title: String,
    /// The steps, in order. Wide steps come first, each on its own row; the rest share a row.
    pub items: Vec<Spanned<Step>>,
}

/// One step.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// The number in its dot, such as `1`.
    pub number: String,
    /// The heading.
    pub title: String,
    /// The paragraph.
    pub text: String,
    /// Whether the step takes a whole row, its text beside its picture.
    #[serde(default)]
    pub wide: bool,
    /// The picture.
    pub visual: StepVisual,
}

/// A step's picture, by `kind`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepVisual {
    /// Apps to ask, the question asked, checked points and a note.
    Setup {
        /// The apps, as small pills.
        apps: Vec<String>,
        /// A last, dashed pill, such as `+ any MCP app`.
        #[serde(default)]
        more: Option<String>,
        /// The question, as the person's message.
        ask: String,
        /// The checked points.
        checks: Vec<Check>,
        /// Under the points.
        #[serde(default)]
        note: Option<String>,
    },
    /// A loose pile of files over a caption.
    Files {
        /// One to twelve files.
        files: Vec<FileItem>,
        /// Under the pile.
        caption: String,
    },
    /// A question and an answer listing flagged rows.
    Chat {
        /// The question.
        ask: String,
        /// The answer's first line.
        answer: String,
        /// The flagged rows.
        rows: Vec<Flagged>,
        /// After the rows, such as `+3 more`.
        #[serde(default)]
        more: Option<String>,
        /// The label before `checked`, such as `Checked`.
        #[serde(default)]
        checked_label: Option<String>,
        /// What the answer read, as small tags.
        #[serde(default)]
        checked: Vec<String>,
        /// Follow-ups, as pills.
        #[serde(default)]
        next: Vec<String>,
    },
    /// A report: a title and tag, dated rows with numbered references, and the sources.
    Report {
        /// The report's title.
        title: String,
        /// At the right of the title, such as `PDF`.
        #[serde(default)]
        tag: Option<String>,
        /// The rows.
        rows: Vec<ReportRow>,
        /// What each reference number stands for.
        #[serde(default)]
        sources: Vec<Source>,
    },
}

/// One checked point.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// In bold.
    pub title: String,
    /// Under it.
    pub text: String,
}

/// One file in a pile.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileItem {
    /// The small type tag, such as `PDF`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The name.
    pub name: String,
}

/// One flagged row of an answer.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flagged {
    /// Such as `14 Mar`.
    pub date: String,
    /// What it is.
    pub text: String,
    /// Such as `$1,500`.
    pub amount: String,
    /// Why it stands out, one line each.
    #[serde(default)]
    pub flags: Vec<String>,
}

/// One row of a report.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportRow {
    /// Such as `14 Mar 23`.
    pub date: String,
    /// What it is.
    pub text: String,
    /// The reference number of its source.
    #[serde(rename = "ref")]
    pub reference: String,
}

/// What a reference number stands for.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// The reference number.
    #[serde(rename = "ref")]
    pub reference: String,
    /// What it is.
    pub text: String,
}

fn blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Whether `email` is an address the template can put in a `mailto:` link as it is.
fn plain_email(email: &str) -> bool {
    let Some((user, host)) = email.split_once('@') else {
        return false;
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    };
    ok(user) && ok(host) && host.contains('.')
}

/// What is wrong with a tile's picture, if anything.
fn tile_problems(v: &TileVisual, found: &mut Vec<String>) {
    match v {
        TileVisual::Merge { sources, .. } => {
            if !(1..=4).contains(&sources.len()) {
                found.push("a merge picture has one to four `sources`".into());
            }
        }
        TileVisual::Search { types, .. } => {
            if !(1..=6).contains(&types.len()) {
                found.push("a search picture has one to six `types`".into());
            }
        }
        TileVisual::Anomaly { values, .. } => {
            if !(2..=24).contains(&values.len()) {
                found.push("an anomaly picture has two to twenty-four `values`".into());
            }
            if values.iter().any(|v| !v.is_finite() || *v < 0.0) {
                found.push("an anomaly picture's `values` are zero or more".into());
            }
        }
        TileVisual::Layering { lanes, .. } => {
            if lanes.len() != 3 {
                found.push("a layering picture has exactly three `lanes`".into());
            }
        }
        TileVisual::Log { entries } => {
            if !(1..=6).contains(&entries.len()) {
                found.push("a log picture has one to six `entries`".into());
            }
        }
        TileVisual::Vault { chips, .. } => {
            if chips.len() > 6 {
                found.push("a vault picture has at most six `chips`".into());
            }
        }
    }
}

/// What is wrong with a step's picture, if anything.
fn step_problems(v: &StepVisual, found: &mut Vec<String>) {
    match v {
        StepVisual::Setup { apps, checks, .. } => {
            if apps.len() > 6 {
                found.push("a setup picture has at most six `apps`".into());
            }
            if !(1..=4).contains(&checks.len()) {
                found.push("a setup picture has one to four `checks`".into());
            }
        }
        StepVisual::Files { files, .. } => {
            if !(1..=12).contains(&files.len()) {
                found.push("a files picture has one to twelve `files`".into());
            }
        }
        StepVisual::Chat { rows, .. } => {
            if !(1..=6).contains(&rows.len()) {
                found.push("a chat picture has one to six `rows`".into());
            }
        }
        StepVisual::Report { rows, sources, .. } => {
            if !(1..=8).contains(&rows.len()) {
                found.push("a report picture has one to eight `rows`".into());
            }
            for r in rows {
                if !sources.is_empty() && !sources.iter().any(|s| s.reference == r.reference) {
                    found.push(format!(
                        "a report row refers to `{}`, which no source names",
                        r.reference
                    ));
                }
            }
        }
    }
}

/// Parses `content/index.toml`, or records its problems.
pub fn parse_index(text: &str, problems: &mut Vec<Problem>) -> Option<Index> {
    let index: Index = match toml::from_str(text) {
        Ok(i) => i,
        Err(e) => {
            problems.push(toml_problem(INDEX, text, &e));
            return None;
        }
    };
    let mut found: Vec<(Option<usize>, String)> = Vec::new();
    let h = &index.hero;
    if blank(&h.wordmark) {
        found.push((None, "[hero] `wordmark` is empty".into()));
    }
    if h.lines.is_empty() || h.lines.iter().any(|l| blank(l)) {
        found.push((
            None,
            "[hero] `lines` needs at least one line, none empty".into(),
        ));
    }
    let words = h.all_words();
    if words.is_empty() || words.iter().any(|w| blank(w)) {
        found.push((
            None,
            "[hero] `words` needs at least one word, none empty".into(),
        ));
    }
    if words.len() > 12 || words.iter().any(|w| w.chars().count() > 32) {
        found.push((
            None,
            "[hero] at most twelve typed words, each at most 32 characters".into(),
        ));
    }
    if let Some(c) = &h.contact {
        let line = Some(line_of(text, c.span().start));
        let c = c.get_ref();
        if !plain_email(&c.email) {
            found.push((
                line,
                format!(
                    "[hero.contact] `email` `{}`: write a plain address, such as name@example.com",
                    c.email
                ),
            ));
        }
        if blank(&c.label) {
            found.push((line, "[hero.contact] `label` is empty".into()));
        }
    }
    if let Some(f) = &index.features {
        for t in &f.tiles {
            let mut msgs = Vec::new();
            tile_problems(&t.get_ref().visual, &mut msgs);
            let line = Some(line_of(text, t.span().start));
            found.extend(msgs.into_iter().map(|m| (line, m)));
        }
    }
    if let Some(s) = &index.steps {
        let mut seen_narrow = false;
        for step in &s.items {
            let line = Some(line_of(text, step.span().start));
            let st = step.get_ref();
            if st.wide && seen_narrow {
                found.push((
                    line,
                    format!(
                        "step `{}` is wide after a step that is not: put wide steps first",
                        st.number
                    ),
                ));
            }
            seen_narrow |= !st.wide;
            let mut msgs = Vec::new();
            step_problems(&st.visual, &mut msgs);
            found.extend(msgs.into_iter().map(|m| (line, m)));
        }
    }
    if found.is_empty() {
        Some(index)
    } else {
        problems.extend(found.into_iter().map(|(line, message)| Problem {
            file: INDEX.into(),
            line,
            message,
        }));
        None
    }
}
