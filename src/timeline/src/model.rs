//! The timeline as data: dates, tracks and their items, the TOML file they are written in
//! (`content/timeline.toml` for `timeline@1`), and the checks every timeline passes before it
//! renders. Generic: a track is events, spans or groups of spans, whatever they stand for.
//!
//! Dates are strings, `"YYYY"`, `"YYYY-MM"` or `"YYYY-MM-DD"`, so a date keeps the precision it
//! was written with. A span's `to` is when the next thing began: exclusive, at the precision
//! written (`to = "2016-01"` ends with December 2015). A span without `from` runs from the start
//! of the timeline; one without `to` is ongoing.

use serde::Deserialize;
use toml::Spanned;

use super::{Problem, safe_link};

/// A date as written: a year, and maybe a month, and maybe a day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Date {
    /// The year, 1 to 9999.
    pub year: u16,
    /// The month, 1 to 12, when written.
    pub month: Option<u8>,
    /// The day of the month, when written (only with a month).
    pub day: Option<u8>,
}

/// The months' short names, for ranges and event dates.
pub(crate) const SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A month's short name; `?` for a month that does not exist (a date built in code and not
/// validated), so rendering never panics.
pub(crate) fn short(m: u8) -> &'static str {
    SHORT
        .get(usize::from(m).wrapping_sub(1))
        .copied()
        .unwrap_or("?")
}

/// The most years a timeline may span: every year is a row.
pub const MAX_YEARS: u16 = 200;

impl Date {
    /// Parses `YYYY`, `YYYY-MM` or `YYYY-MM-DD`: four-digit years, two-digit months and days,
    /// and only days the month has.
    pub fn parse(s: &str) -> Result<Date, String> {
        let bad = || format!("`{s}` is not a date: write \"YYYY\", \"YYYY-MM\" or \"YYYY-MM-DD\"");
        let parts: Vec<&str> = s.split('-').collect();
        let num = |p: &str, len: usize| {
            (p.len() == len && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse::<u16>().ok())
                .flatten()
        };
        if parts.is_empty() || parts.len() > 3 {
            return Err(bad());
        }
        let year = num(parts[0], 4).filter(|y| *y >= 1).ok_or_else(bad)?;
        let month = match parts.get(1) {
            Some(p) => Some(num(p, 2).ok_or_else(bad)?),
            None => None,
        };
        if let Some(m) = month
            && !(1..=12).contains(&m)
        {
            return Err(format!("`{s}`: there is no month {m}"));
        }
        let day = match parts.get(2) {
            Some(p) => Some(num(p, 2).ok_or_else(bad)?),
            None => None,
        };
        if let (Some(m), Some(d)) = (month, day) {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            let days = match m {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            if d < 1 || d > days {
                return Err(format!(
                    "`{s}`: {} {year} has no day {d}",
                    SHORT[m as usize - 1]
                ));
            }
        }
        Ok(Date {
            year,
            month: month.map(|m| m as u8),
            day: day.map(|d| d as u8),
        })
    }

    /// Months since year 0, counting a year alone as its January.
    pub fn month_index(self) -> i64 {
        i64::from(self.year) * 12 + i64::from(self.month.unwrap_or(1)) - 1
    }

    /// A key that orders dates by when they begin: a year alone is its 1 January, a month its
    /// first day.
    pub fn key(self) -> i64 {
        self.month_index() * 31 + i64::from(self.day.unwrap_or(1)) - 1
    }

    /// The date as written, or only its year when `hide_month`.
    pub fn iso(self, hide_month: bool) -> String {
        match (self.month, self.day) {
            (Some(m), Some(d)) if !hide_month => format!("{:04}-{m:02}-{d:02}", self.year),
            (Some(m), None) if !hide_month => format!("{:04}-{m:02}", self.year),
            _ => format!("{:04}", self.year),
        }
    }

    /// The date for people: `14 Mar 2019`, `Mar 2019` or `2019`; only the year when
    /// `hide_month`.
    pub fn text(self, hide_month: bool) -> String {
        match (self.month, self.day) {
            (Some(m), Some(d)) if !hide_month => {
                format!("{d} {} {}", short(m), self.year)
            }
            (Some(m), _) if !hide_month => format!("{} {}", short(m), self.year),
            _ => self.year.to_string(),
        }
    }
}

/// A track's colour role, drawn with the template's tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colour {
    Accent,
    Orange,
    Green,
    Blue,
    Pink,
    Grey,
}

impl Colour {
    /// Every role, as written.
    pub const ALL: [Colour; 6] = [
        Colour::Accent,
        Colour::Orange,
        Colour::Green,
        Colour::Blue,
        Colour::Pink,
        Colour::Grey,
    ];

    /// The role as written in the file and in class names (`tl-c-green`).
    pub fn name(self) -> &'static str {
        match self {
            Colour::Accent => "accent",
            Colour::Orange => "orange",
            Colour::Green => "green",
            Colour::Blue => "blue",
            Colour::Pink => "pink",
            Colour::Grey => "grey",
        }
    }

    /// The role `s` names.
    pub fn parse(s: &str) -> Option<Colour> {
        Colour::ALL.into_iter().find(|c| c.name() == s)
    }
}

/// Whether a track can be hidden, and whether it is shown at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    /// Always shown: a label in the key, never a switch.
    Fixed,
    /// A switch, shown at first.
    On,
    /// A switch, hidden at first.
    Off,
}

impl Toggle {
    /// The mode as written.
    pub fn name(self) -> &'static str {
        match self {
            Toggle::Fixed => "fixed",
            Toggle::On => "on",
            Toggle::Off => "off",
        }
    }

    /// Whether the track is shown before a viewer changes anything.
    pub fn shown(self) -> bool {
        self != Toggle::Off
    }
}

/// A whole timeline: its tracks, in the order the key lists them and the side columns take
/// them, left to right.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub tracks: Vec<Track>,
}

/// One track.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// Lowercase letters, digits and `-`; unique in the timeline. Names the track in the HTML
    /// and in a viewer's remembered switches.
    pub id: String,
    /// The track's name in the key.
    pub label: String,
    pub colour: Colour,
    pub toggle: Toggle,
    pub items: Items,
    /// A groups track's word for what each group is (such as "Legal name"), shown small at
    /// every group's foot; nothing when `None`.
    pub group_label: Option<String>,
    /// A groups track's word for what each child span is (such as "Common name"), shown small
    /// under each child's name and dates; nothing when `None`.
    pub child_label: Option<String>,
    /// The line of the file that begins the track, when it came from one.
    pub line: Option<usize>,
}

/// A track's items, by kind.
#[derive(Clone, Debug, PartialEq)]
pub enum Items {
    /// Points in time, listed beside the spine.
    Events(Vec<Event>),
    /// Bars from one date to another, in a side column; `inside` names a `groups` track whose
    /// column they share (children on its left half, these bars on its right half).
    Spans {
        inside: Option<String>,
        spans: Vec<Span>,
    },
    /// Spans that contain other spans.
    Groups(Vec<Group>),
}

impl Items {
    /// The kind as written.
    pub fn kind(&self) -> &'static str {
        match self {
            Items::Events(_) => "events",
            Items::Spans { .. } => "spans",
            Items::Groups(_) => "groups",
        }
    }
}

/// A point in time.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub title: String,
    pub date: Date,
    /// A site path, a fragment, or an `http(s)` or `mailto` URL.
    pub href: Option<String>,
    /// The month (and day) place the event but are never printed.
    pub hide_month: bool,
    /// Text drawn as a bar and left out of the HTML.
    pub redact: Option<String>,
    pub line: Option<usize>,
}

/// A bar from `from` to `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub label: String,
    pub sublabel: Option<String>,
    /// When it began; from the start of the timeline when `None`.
    pub from: Option<Date>,
    /// When the next thing began (exclusive); ongoing when `None`.
    pub to: Option<Date>,
    /// The months place the span but are never printed: its range shows years.
    pub hide_month: bool,
    /// Text drawn as a bar and left out of the HTML.
    pub redact: Option<String>,
    pub line: Option<usize>,
}

/// A span that contains other spans.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub span: Span,
    /// What fills the group's time its children leave uncovered: set, the group's ground is
    /// hatched and its footer names it.
    pub gap_label: Option<String>,
    /// Spans inside the group, within its dates, one after another.
    pub children: Vec<Span>,
}

impl Span {
    /// Where the span begins, as an order key; the start of time when it has no `from`.
    pub(crate) fn lo(&self) -> i64 {
        self.from.map_or(i64::MIN, Date::key)
    }

    /// Where the span ends (exclusive), as an order key; the end of time when ongoing.
    pub(crate) fn hi(&self) -> i64 {
        self.to.map_or(i64::MAX, Date::key)
    }
}

// ---- the file ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    track: Vec<Spanned<RawTrack>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTrack {
    id: String,
    label: String,
    kind: String,
    colour: String,
    #[serde(default)]
    toggle: Option<String>,
    #[serde(default)]
    inside: Option<String>,
    #[serde(default)]
    group_label: Option<String>,
    #[serde(default)]
    child_label: Option<String>,
    #[serde(default)]
    event: Vec<Spanned<RawEvent>>,
    #[serde(default)]
    span: Vec<Spanned<RawSpan>>,
    #[serde(default)]
    group: Vec<Spanned<RawGroup>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEvent {
    title: String,
    date: String,
    #[serde(default)]
    href: Option<String>,
    #[serde(default)]
    hide_month: bool,
    #[serde(default)]
    redact: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpan {
    label: String,
    #[serde(default)]
    sublabel: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    hide_month: bool,
    #[serde(default)]
    redact: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    label: String,
    #[serde(default)]
    sublabel: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    hide_month: bool,
    #[serde(default)]
    redact: Option<String>,
    #[serde(default)]
    gap_label: Option<String>,
    #[serde(default)]
    span: Vec<Spanned<RawSpan>>,
}

/// The line of `text` that byte `at` is on, from 1.
fn line_of(text: &str, at: usize) -> usize {
    text[..at.min(text.len())].matches('\n').count() + 1
}

/// Parses a timeline file, `file` naming it in problems, and checks it ([`validate`]): the
/// timeline, or every problem with it, each with its line.
pub fn parse(file: &str, text: &str) -> Result<Timeline, Vec<Problem>> {
    let mut problems = Vec::new();
    let raw: RawFile = match toml::from_str(text) {
        Ok(r) => r,
        Err(e) => {
            return Err(vec![Problem {
                file: file.into(),
                line: e.span().map(|s| line_of(text, s.start)),
                message: e.message().trim().to_string(),
            }]);
        }
    };
    let mut push = |line: usize, message: String| {
        problems.push(Problem {
            file: file.into(),
            line: Some(line),
            message,
        })
    };
    let date =
        |line: usize, what: &str, s: &Option<String>, push: &mut dyn FnMut(usize, String)| {
            s.as_deref().and_then(|s| match Date::parse(s) {
                Ok(d) => Some(d),
                Err(e) => {
                    push(line, format!("`{what}`: {e}"));
                    None
                }
            })
        };
    let span_of = |raw: &Spanned<RawSpan>, push: &mut dyn FnMut(usize, String)| {
        let line = line_of(text, raw.span().start);
        let r = raw.get_ref();
        Span {
            label: r.label.clone(),
            sublabel: r.sublabel.clone(),
            from: date(line, "from", &r.from, push),
            to: date(line, "to", &r.to, push),
            hide_month: r.hide_month,
            redact: r.redact.clone(),
            line: Some(line),
        }
    };
    let mut tracks = Vec::new();
    for raw in &raw.track {
        let line = line_of(text, raw.span().start);
        let t = raw.get_ref();
        let colour = Colour::parse(&t.colour);
        if colour.is_none() {
            push(
                line,
                format!(
                    "track `{}`: colour `{}` is not a role: use accent, orange, green, blue, pink or grey",
                    t.id, t.colour
                ),
            );
        }
        let toggle = match t.toggle.as_deref() {
            None | Some("on") => Some(Toggle::On),
            Some("off") => Some(Toggle::Off),
            Some("fixed") => Some(Toggle::Fixed),
            Some(other) => {
                push(
                    line,
                    format!(
                        "track `{}`: toggle `{other}`: use \"fixed\" (always shown), \"on\" or \"off\" (a switch, shown or hidden at first)",
                        t.id
                    ),
                );
                None
            }
        };
        let wrong = |listed: &str| {
            format!(
                "track `{}` is kind `{}`, so it cannot list [[track.{listed}]]: events list [[track.event]], spans [[track.span]], groups [[track.group]]",
                t.id, t.kind
            )
        };
        let items = match t.kind.as_str() {
            "events" => {
                if !t.span.is_empty() {
                    push(line, wrong("span"));
                }
                if !t.group.is_empty() {
                    push(line, wrong("group"));
                }
                Items::Events(
                    t.event
                        .iter()
                        .filter_map(|raw| {
                            let line = line_of(text, raw.span().start);
                            let e = raw.get_ref();
                            let d = date(line, "date", &Some(e.date.clone()), &mut push)?;
                            Some(Event {
                                title: e.title.clone(),
                                date: d,
                                href: e.href.clone(),
                                hide_month: e.hide_month,
                                redact: e.redact.clone(),
                                line: Some(line),
                            })
                        })
                        .collect(),
                )
            }
            "spans" => {
                if !t.event.is_empty() {
                    push(line, wrong("event"));
                }
                if !t.group.is_empty() {
                    push(line, wrong("group"));
                }
                Items::Spans {
                    inside: t.inside.clone(),
                    spans: t.span.iter().map(|s| span_of(s, &mut push)).collect(),
                }
            }
            "groups" => {
                if !t.event.is_empty() {
                    push(line, wrong("event"));
                }
                if !t.span.is_empty() {
                    push(line, wrong("span"));
                }
                Items::Groups(
                    t.group
                        .iter()
                        .map(|raw| {
                            let line = line_of(text, raw.span().start);
                            let g = raw.get_ref();
                            Group {
                                span: Span {
                                    label: g.label.clone(),
                                    sublabel: g.sublabel.clone(),
                                    from: date(line, "from", &g.from, &mut push),
                                    to: date(line, "to", &g.to, &mut push),
                                    hide_month: g.hide_month,
                                    redact: g.redact.clone(),
                                    line: Some(line),
                                },
                                gap_label: g.gap_label.clone(),
                                children: g.span.iter().map(|s| span_of(s, &mut push)).collect(),
                            }
                        })
                        .collect(),
                )
            }
            other => {
                push(
                    line,
                    format!(
                        "track `{}`: kind `{other}`: use \"events\", \"spans\" or \"groups\"",
                        t.id
                    ),
                );
                continue;
            }
        };
        if (t.group_label.is_some() || t.child_label.is_some()) && t.kind != "groups" {
            push(
                line,
                format!(
                    "track `{}`: `group_label` and `child_label` belong to a groups track",
                    t.id
                ),
            );
        }
        if t.inside.is_some() && t.kind != "spans" {
            push(
                line,
                format!(
                    "track `{}`: only a spans track can be drawn `inside` a groups track",
                    t.id
                ),
            );
        }
        let (Some(colour), Some(toggle)) = (colour, toggle) else {
            continue;
        };
        tracks.push(Track {
            id: t.id.clone(),
            label: t.label.clone(),
            colour,
            toggle,
            items,
            group_label: t.group_label.clone().filter(|l| !l.trim().is_empty()),
            child_label: t.child_label.clone().filter(|l| !l.trim().is_empty()),
            line: Some(line),
        });
    }
    let timeline = Timeline { tracks };
    if problems.is_empty() {
        problems = validate(file, &timeline);
    }
    if problems.is_empty() {
        Ok(timeline)
    } else {
        problems.sort();
        problems.dedup();
        Err(problems)
    }
}

/// Everything wrong with a timeline, `file` naming it in problems: track ids, labels, links,
/// dates in order, overlaps, children outside their group, `inside`, and redactions, which must
/// leave no trace of their text in the rendered HTML. Empty when it renders as written. A
/// timeline built in code (a blog's posts track) is checked the same way before it renders.
pub fn validate(file: &str, t: &Timeline) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut push = |line: Option<usize>, message: String| {
        problems.push(Problem {
            file: file.into(),
            line,
            message,
        })
    };
    let mut ids: Vec<&str> = Vec::new();
    let mut dated = false;
    for track in &t.tracks {
        let id = track.id.as_str();
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            push(
                track.line,
                format!("track id `{id}`: use lowercase letters, digits and `-`"),
            );
        }
        if ids.contains(&id) {
            push(
                track.line,
                format!("track id `{id}` is used twice: each track needs its own"),
            );
        }
        ids.push(id);
        if track.label.trim().is_empty() {
            push(track.line, format!("track `{id}`: `label` is empty"));
        }
        match &track.items {
            Items::Events(events) => {
                for e in events {
                    dated = true;
                    text_check(
                        id,
                        e.line,
                        "title",
                        &e.title,
                        &e.redact,
                        &[],
                        e.href.as_deref(),
                        &mut push,
                    );
                    if let Some(h) = &e.href
                        && !safe_link(h)
                    {
                        push(
                            e.line,
                            format!(
                                "track `{id}`: `href` `{h}`: use a site path, a #fragment, or an http(s) or mailto URL"
                            ),
                        );
                    }
                }
            }
            Items::Spans { inside, spans } => {
                for s in spans {
                    dated |= s.from.is_some() || s.to.is_some();
                    text_check(
                        id,
                        s.line,
                        "label",
                        &s.label,
                        &s.redact,
                        &[&s.sublabel],
                        None,
                        &mut push,
                    );
                }
                if let Some(parent) = inside {
                    match t.tracks.iter().find(|p| &p.id == parent) {
                        Some(p) if matches!(p.items, Items::Groups(_)) => {
                            let others = t
                                .tracks
                                .iter()
                                .filter(|o| matches!(&o.items, Items::Spans { inside: Some(i), .. } if i == parent))
                                .count();
                            if others > 1 {
                                push(
                                    track.line,
                                    format!(
                                        "track `{id}`: more than one spans track is drawn inside `{parent}`; a groups track holds one"
                                    ),
                                );
                            }
                        }
                        Some(_) => push(
                            track.line,
                            format!(
                                "track `{id}`: `inside = \"{parent}\"` names a track that is not kind \"groups\""
                            ),
                        ),
                        None => push(
                            track.line,
                            format!("track `{id}`: `inside = \"{parent}\"` names no track"),
                        ),
                    }
                }
                spans_check(id, "span", spans, &mut push);
            }
            Items::Groups(groups) => {
                for g in groups {
                    let s = &g.span;
                    dated |= s.from.is_some() || s.to.is_some();
                    text_check(
                        id,
                        s.line,
                        "label",
                        &s.label,
                        &s.redact,
                        &[&s.sublabel, &g.gap_label],
                        None,
                        &mut push,
                    );
                    for c in &g.children {
                        text_check(
                            id,
                            c.line,
                            "label",
                            &c.label,
                            &c.redact,
                            &[&c.sublabel],
                            None,
                            &mut push,
                        );
                        let (lo, hi) = (
                            c.from.map_or(s.lo(), Date::key),
                            c.to.map_or(s.hi(), Date::key),
                        );
                        if lo < s.lo() || hi > s.hi() {
                            push(
                                c.line,
                                format!(
                                    "track `{id}`: `{}` runs outside its group `{}` ({}); keep a child's dates within its group's",
                                    shown(&c.label, &c.redact),
                                    shown(&s.label, &s.redact),
                                    super::html::range(s)
                                ),
                            );
                        }
                    }
                    let children: Vec<Span> = g
                        .children
                        .iter()
                        .map(|c| Span {
                            from: c.from.or(s.from),
                            to: c.to.or(s.to),
                            hide_month: c.hide_month || s.hide_month,
                            ..c.clone()
                        })
                        .collect();
                    spans_check(id, "child span", &children, &mut push);
                }
                let spans: Vec<Span> = groups.iter().map(|g| g.span.clone()).collect();
                spans_check(id, "group", &spans, &mut push);
            }
        }
    }
    if !dated {
        push(
            None,
            "the timeline has no dated items: add an event, or a span with `from` or `to`".into(),
        );
    }
    // Dates built in code are checked as the file's are; then the span of years.
    let mut years: Vec<u16> = Vec::new();
    for (line, what, d) in dates(t) {
        match date_problem(d) {
            Some(why) => push(line, format!("`{what}`: {why}")),
            None => years.push(d.year),
        }
    }
    if let (Some(lo), Some(hi)) = (years.iter().min(), years.iter().max())
        && hi - lo > MAX_YEARS
    {
        push(
            None,
            format!(
                "the timeline spans {} years ({lo} to {hi}); every year is a row, so keep it within {MAX_YEARS}",
                hi - lo
            ),
        );
    }
    if problems.is_empty() {
        // A redaction is only as good as the page: its text must appear nowhere in it.
        let html = super::html::fragment(t, None);
        for Redaction { line, text: r, .. } in redactions(t) {
            if super::redact::leaks(&html, r) {
                problems.push(Problem {
                    file: file.into(),
                    line,
                    message: if super::redact::names_own_words(r, &[]) {
                        "the text this item redacts is also words the timeline prints itself (a month, a label); redact a longer or different text".into()
                    } else {
                        "the text this item redacts still appears elsewhere in the timeline; redact it there too, or redact a different text".into()
                    },
                });
            }
        }
    }
    problems.sort();
    problems.dedup();
    problems
}

/// Every date in the timeline, with its item's line and what it is.
fn dates(t: &Timeline) -> Vec<(Option<usize>, &'static str, Date)> {
    let mut out = Vec::new();
    let span = |s: &Span, out: &mut Vec<(Option<usize>, &'static str, Date)>| {
        out.extend(s.from.map(|d| (s.line, "from", d)));
        out.extend(s.to.map(|d| (s.line, "to", d)));
    };
    for track in &t.tracks {
        match &track.items {
            Items::Events(es) => out.extend(es.iter().map(|e| (e.line, "date", e.date))),
            Items::Spans { spans, .. } => spans.iter().for_each(|s| span(s, &mut out)),
            Items::Groups(gs) => {
                for g in gs {
                    span(&g.span, &mut out);
                    g.children.iter().for_each(|c| span(c, &mut out));
                }
            }
        }
    }
    out
}

/// Why a date (perhaps built in code) is not one [`Date::parse`] would answer, if it is not.
fn date_problem(d: Date) -> Option<String> {
    if !(1..=9999).contains(&d.year) {
        return Some(format!("the year {} is not from 1 to 9999", d.year));
    }
    match (d.month, d.day) {
        (None, Some(_)) => Some("a day needs a month".into()),
        (Some(m), _) if !(1..=12).contains(&m) => Some(format!("there is no month {m}")),
        (Some(m), Some(day)) => {
            let text = format!("{:04}-{m:02}-{day:02}", d.year);
            Date::parse(&text).err()
        }
        _ => None,
    }
}

/// An item's text: not empty, and a redaction that names text the item has and its link lacks.
#[allow(clippy::too_many_arguments)]
fn text_check(
    id: &str,
    line: Option<usize>,
    what: &str,
    label: &str,
    redact: &Option<String>,
    extra: &[&Option<String>],
    href: Option<&str>,
    push: &mut dyn FnMut(Option<usize>, String),
) {
    if label.trim().is_empty() {
        push(line, format!("track `{id}`: an item's `{what}` is empty"));
    }
    let Some(r) = redact else {
        return;
    };
    if r.trim().is_empty() {
        push(
            line,
            format!("track `{id}`: `redact` is empty: name the text to hide, or remove it"),
        );
        return;
    }
    let found = label.contains(r.as_str())
        || extra
            .iter()
            .any(|x| x.as_deref().is_some_and(|x| x.contains(r.as_str())));
    if !found {
        push(
            line,
            format!(
                "track `{id}`: the `redact` text does not occur in this item's `{what}`; copy it exactly"
            ),
        );
    }
    if href.is_some_and(|h| h.contains(r.as_str())) {
        push(
            line,
            format!(
                "track `{id}`: the `redact` text occurs in `href`, which cannot be hidden; link elsewhere"
            ),
        );
    }
}

/// One item's redaction: the item's line, the text it hides, and the item's texts as written
/// that hold it (its title, label or sublabel), the redacted text whole within them.
#[derive(Clone, Debug, PartialEq)]
pub struct Redaction<'a> {
    pub line: Option<usize>,
    pub text: &'a str,
    pub written: Vec<&'a str>,
}

/// Every redaction in the timeline, with the line of its item: a page that embeds the timeline
/// checks that none of these texts appears anywhere else on it, and other pages of its site
/// check that no item's text as written ([`Redaction::written`]) does.
pub fn redactions(t: &Timeline) -> Vec<Redaction<'_>> {
    let mut all: Vec<(Option<usize>, &Option<String>, Vec<&str>)> = Vec::new();
    for track in &t.tracks {
        match &track.items {
            Items::Events(es) => all.extend(
                es.iter()
                    .map(|e| (e.line, &e.redact, vec![e.title.as_str()])),
            ),
            Items::Spans { spans, .. } => {
                all.extend(spans.iter().map(|s| (s.line, &s.redact, span_texts(s))))
            }
            Items::Groups(gs) => {
                for g in gs {
                    all.push((g.span.line, &g.span.redact, span_texts(&g.span)));
                    all.extend(
                        g.children
                            .iter()
                            .map(|c| (c.line, &c.redact, span_texts(c))),
                    );
                }
            }
        }
    }
    all.into_iter()
        .filter_map(|(line, r, texts)| {
            let text = r.as_deref().filter(|r| !r.trim().is_empty())?;
            let written = texts.into_iter().filter(|w| w.contains(text)).collect();
            Some(Redaction {
                line,
                text,
                written,
            })
        })
        .collect()
}

/// A span's texts as written: its label, and its sublabel when it has one.
fn span_texts(s: &Span) -> Vec<&str> {
    let mut texts = vec![s.label.as_str()];
    texts.extend(s.sublabel.as_deref());
    texts
}

/// A label for a problem message, with its redaction left out.
fn shown(label: &str, redact: &Option<String>) -> String {
    match redact.as_deref().filter(|r| !r.is_empty()) {
        Some(r) => label.replace(r, "…"),
        None => label.to_string(),
    }
}

/// Spans that must follow one another: each begins before it ends, and no two overlap (they
/// may touch: one's `to` is the next one's `from`).
fn spans_check(id: &str, what: &str, spans: &[Span], push: &mut dyn FnMut(Option<usize>, String)) {
    for s in spans {
        if let (Some(f), Some(t)) = (s.from, s.to)
            && f.key() >= t.key()
        {
            push(
                s.line,
                format!(
                    "track `{id}`: `{}` ends (`to = \"{}\"`) before it begins (`from = \"{}\"`); `to` is when the next thing began, so a span within one month ends at the next month",
                    shown(&s.label, &s.redact),
                    t.iso(s.hide_month),
                    f.iso(s.hide_month)
                ),
            );
        }
    }
    for (i, a) in spans.iter().enumerate() {
        for b in &spans[i + 1..] {
            if a.lo() < b.hi() && b.lo() < a.hi() {
                push(
                    b.line,
                    format!(
                        "track `{id}`: {what} `{}` overlaps `{}`{}; in one track they follow one another (one's `to` may be the next one's `from`)",
                        shown(&b.label, &b.redact),
                        shown(&a.label, &a.redact),
                        a.line.map(|l| format!(" (line {l})")).unwrap_or_default()
                    ),
                );
            }
        }
    }
}
