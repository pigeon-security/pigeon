//! The content: `content/index.toml`, the page as structured blocks: the hero (wordmark,
//! headline, typed words, intro, status and contact; for `fly@1` since its 1.1.0, an optional
//! accented ending to the wordmark); since 1.1.0, quotes a reader may recognise
//! (`familiar`), outcomes beside an example timeline (`outcomes`), a list to read before
//! starting (`before`), a story with a photo from `static/` (`story`) and a closing invitation
//! (`closing`; for `fly@1` since its 1.2.0, with an optional note after its button); and the
//! feature tiles and numbered steps, each with a small picture of a `kind` from a fixed set and
//! that kind's few fields (a step's picture is optional). Unknown keys and kinds are refused,
//! with their line, and so is anything the page cannot draw.

use serde::Deserialize;
use toml::Spanned;

use super::{Problem, line_of, toml_problem};

pub(crate) const INDEX: &str = "content/index.toml";

/// The page. Its blocks render in a fixed order: the hero, `familiar`, `outcomes`, `before`,
/// `steps`, `features`, then `story` beside `closing`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    /// The block at the top.
    pub hero: Hero,
    /// Quotes a reader may recognise, and a note under them.
    #[serde(default)]
    pub familiar: Option<Spanned<Familiar>>,
    /// What the reader gets: numbered outcomes beside an example timeline.
    #[serde(default)]
    pub outcomes: Option<Spanned<Outcomes>>,
    /// A short list to read before starting: safety and limits.
    #[serde(default)]
    pub before: Option<Spanned<Before>>,
    /// The feature tiles, if any.
    #[serde(default)]
    pub features: Option<Features>,
    /// The numbered steps, if any.
    #[serde(default)]
    pub steps: Option<Steps>,
    /// A first-person story with an optional photo, beside `closing`.
    #[serde(default)]
    pub story: Option<Spanned<Story>>,
    /// A closing invitation with an email button.
    #[serde(default)]
    pub closing: Option<Spanned<Closing>>,
}

/// Quotes a reader may recognise: a label, a heading, the quotes, and a note under them.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Familiar {
    /// The small label above the heading.
    pub label: String,
    /// The heading.
    pub title: String,
    /// One to nine quotes, without their quotation marks.
    pub quotes: Vec<String>,
    /// The note's first words, in bold.
    #[serde(default)]
    pub note_lead: Option<String>,
    /// The rest of the note.
    #[serde(default)]
    pub note: Option<String>,
}

/// What the reader gets: numbered outcomes, and an example timeline beside them.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcomes {
    /// The small label above the heading.
    pub label: String,
    /// The heading.
    pub title: String,
    /// One to six outcomes, numbered in order.
    pub items: Vec<Outcome>,
    /// The example timeline, if any.
    #[serde(default)]
    pub timeline: Option<Timeline>,
}

/// One outcome.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    /// In bold.
    pub title: String,
    /// Under it.
    pub text: String,
}

/// An example timeline: a title, a tag, and dated events.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timeline {
    /// Such as `Your timeline`.
    pub title: String,
    /// At the right of the title, such as `example`.
    #[serde(default)]
    pub tag: Option<String>,
    /// One to ten events, in order.
    pub events: Vec<Event>,
}

/// One event on a timeline.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    /// Such as `May 2023`.
    pub date: String,
    /// What happened.
    pub text: String,
    /// Where it was found, such as `bank email`.
    pub source: String,
    /// Why it stands out. An event with a flag gets the accent dot.
    #[serde(default)]
    pub flag: Option<String>,
}

/// A short list to read before starting: a title and points.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Before {
    /// Such as `Before you start`.
    pub title: String,
    /// One to eight points.
    pub items: Vec<Point>,
}

/// One point: its lead in bold, then text, a link, or both.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    /// In bold.
    pub lead: String,
    /// After the lead.
    #[serde(default)]
    pub text: Option<String>,
    /// After the text.
    #[serde(default)]
    pub link: Option<Link>,
}

/// A link: its text and where it goes.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    /// The link's text.
    pub title: String,
    /// A site path, or an `http(s)` or `mailto` URL.
    pub url: String,
}

/// A first-person story: a title, paragraphs, a photo in one of them, and a signature.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Story {
    /// The heading.
    pub title: String,
    /// One to eight paragraphs.
    pub paragraphs: Vec<String>,
    /// A photo the text of one paragraph wraps around.
    #[serde(default)]
    pub photo: Option<Photo>,
    /// Under the story, such as the writer's name.
    #[serde(default)]
    pub signature: Option<String>,
}

/// A photo from the repository's `static/`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Photo {
    /// Its site path, such as `/story/photo.webp`: a file under `static/`.
    pub src: String,
    /// What it shows, for screen readers.
    pub alt: String,
    /// The paragraph it sits in, counting from one.
    #[serde(default = "first")]
    pub paragraph: usize,
}

fn first() -> usize {
    1
}

/// A closing invitation: a heading, a line and an email button.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closing {
    /// The heading.
    pub title: String,
    /// The line under it.
    pub text: String,
    /// The email button.
    #[serde(default)]
    pub contact: Option<Contact>,
    /// `fly@1` since 1.2.0: a short line drawn after the email button, in the same row, past a
    /// `•`, in the muted colour. Absent or empty draws nothing. `branding@1` refuses it.
    #[serde(default)]
    pub note: Option<String>,
}

impl Closing {
    /// The closing's note, if it has one that is not blank.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref().filter(|n| !blank(n))
    }
}

/// The hero.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hero {
    /// Beside the mark, such as `pigeon`.
    pub wordmark: String,
    /// `fly@1` since 1.1.0: text drawn right after the wordmark, in the same `.wm` element, in
    /// the accent (such as `.test`). Absent or empty draws nothing. `branding@1` refuses it.
    #[serde(default)]
    pub wordmark_accent: Option<String>,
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
    /// The wordmark's accented ending, if it has one that is not blank.
    pub fn accent(&self) -> Option<&str> {
        self.wordmark_accent.as_deref().filter(|a| !blank(a))
    }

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
    /// Monthly amounts before (grey) and after (pink) a turning point, with extra amounts
    /// stacked on some months, each in its own colour with the excuse given for it, under a
    /// dashed line at `cap`.
    Excuses {
        /// What the picture shows, for screen readers.
        label: String,
        /// The amount the dashed line marks.
        cap: f64,
        /// Above the line's start, such as `$10,000`.
        cap_label: String,
        /// Beside the turning point, such as `they get access`.
        #[serde(default)]
        access: Option<String>,
        /// Zero to twelve amounts before the turning point.
        #[serde(default)]
        before: Vec<f64>,
        /// One to twenty-four amounts after it.
        after: Vec<f64>,
        /// One to three extra amounts, each on a month after the turning point.
        excuses: Vec<Excuse>,
    },
}

/// An extra amount, the excuse given for it, and an optional note beside it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Excuse {
    /// The month after the turning point it lands on, counting from one.
    pub month: usize,
    /// The extra amount, stacked on that month.
    pub amount: f64,
    /// The excuse, in the legend.
    pub text: String,
    /// Beside the top of its bar, such as `lockout, same week`.
    #[serde(default)]
    pub note: Option<String>,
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
    /// The picture, if any. Steps without one are text only.
    #[serde(default)]
    pub visual: Option<StepVisual>,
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
        TileVisual::Excuses {
            cap,
            before,
            after,
            excuses,
            ..
        } => {
            if !cap.is_finite() || *cap <= 0.0 {
                found.push("an excuses picture's `cap` is more than zero".into());
            }
            if before.len() > 12 {
                found.push("an excuses picture has at most twelve `before` amounts".into());
            }
            if !(1..=24).contains(&after.len()) {
                found.push("an excuses picture has one to twenty-four `after` amounts".into());
            }
            let amounts = before
                .iter()
                .chain(after)
                .chain(excuses.iter().map(|e| &e.amount));
            if amounts.clone().any(|v| !v.is_finite() || *v < 0.0) {
                found.push("an excuses picture's amounts are zero or more".into());
            }
            if !(1..=3).contains(&excuses.len()) {
                found.push("an excuses picture has one to three `excuses`".into());
            }
            let mut months: Vec<usize> = excuses.iter().map(|e| e.month).collect();
            if months.iter().any(|m| *m == 0 || *m > after.len()) {
                found.push(format!(
                    "an excuse's `month` counts from one, up to the {} `after` amounts",
                    after.len()
                ));
            }
            months.sort_unstable();
            months.dedup();
            if months.len() != excuses.len() {
                found.push("two excuses land on the same `month`".into());
            }
        }
    }
}

/// The site path a story photo names, without its leading slash, if it is one the template can
/// serve from `static/`: a plain path to an image.
pub fn photo_path(src: &str) -> Option<&str> {
    let rest = src.strip_prefix('/')?;
    let lower = rest.to_ascii_lowercase();
    let image = [".webp", ".png", ".jpg", ".jpeg", ".avif"]
        .iter()
        .any(|e| lower.ends_with(e));
    let plain = !rest.is_empty()
        && !rest.starts_with('/')
        && !rest
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    (image && plain).then_some(rest)
}

/// What is wrong with the blocks around the tiles and steps, each with its line.
fn block_problems(index: &Index, text: &str, found: &mut Vec<(Option<usize>, String)>) {
    let at = |span: std::ops::Range<usize>| Some(line_of(text, span.start));
    if let Some(f) = &index.familiar {
        let line = at(f.span());
        let f = f.get_ref();
        if !(1..=9).contains(&f.quotes.len()) || f.quotes.iter().any(|q| blank(q)) {
            found.push((
                line,
                "[familiar] has one to nine `quotes`, none empty".into(),
            ));
        }
    }
    if let Some(o) = &index.outcomes {
        let line = at(o.span());
        let o = o.get_ref();
        if !(1..=6).contains(&o.items.len()) {
            found.push((line, "[outcomes] has one to six `items`".into()));
        }
        if let Some(t) = &o.timeline
            && !(1..=10).contains(&t.events.len())
        {
            found.push((line, "[outcomes.timeline] has one to ten `events`".into()));
        }
    }
    if let Some(b) = &index.before {
        let line = at(b.span());
        let b = b.get_ref();
        if !(1..=8).contains(&b.items.len()) {
            found.push((line, "[before] has one to eight `items`".into()));
        }
        for p in &b.items {
            if p.text.is_none() && p.link.is_none() {
                found.push((
                    line,
                    format!("[before] point `{}` needs `text`, a `link` or both", p.lead),
                ));
            }
            if let Some(l) = &p.link
                && !super::safe_link(&l.url)
            {
                found.push((
                    line,
                    format!(
                        "[before] link `{}` goes to `{}`: use a site path, or an http(s) or mailto URL",
                        l.title, l.url
                    ),
                ));
            }
        }
    }
    if let Some(s) = &index.story {
        let line = at(s.span());
        let s = s.get_ref();
        if !(1..=8).contains(&s.paragraphs.len()) || s.paragraphs.iter().any(|p| blank(p)) {
            found.push((
                line,
                "[story] has one to eight `paragraphs`, none empty".into(),
            ));
        }
        if let Some(p) = &s.photo {
            if photo_path(&p.src).is_none() {
                found.push((
                    line,
                    format!(
                        "[story.photo] `src` `{}`: name an image under static/ by its site path, such as /story/photo.webp",
                        p.src
                    ),
                ));
            }
            if p.paragraph == 0 || p.paragraph > s.paragraphs.len() {
                found.push((
                    line,
                    format!(
                        "[story.photo] `paragraph` counts from one, up to the {} paragraphs",
                        s.paragraphs.len()
                    ),
                ));
            }
            if blank(&p.alt) {
                found.push((line, "[story.photo] `alt` says what the photo shows".into()));
            }
        }
    }
    if let Some(c) = &index.closing {
        let line = at(c.span());
        if let Some(contact) = &c.get_ref().contact
            && !plain_email(&contact.email)
        {
            found.push((
                line,
                format!(
                    "[closing.contact] `email` `{}`: write a plain address, such as name@example.com",
                    contact.email
                ),
            ));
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
            if let Some(v) = &st.visual {
                step_problems(v, &mut msgs);
            }
            found.extend(msgs.into_iter().map(|m| (line, m)));
        }
    }
    block_problems(&index, text, &mut found);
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
