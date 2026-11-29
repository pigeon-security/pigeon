//! The timeline as HTML: a key of tracks (labels for fixed tracks, switches for the others),
//! then one grid, its rows and columns computed here, so the page reads in order and in colour
//! with no script. The script ([`crate::JS`]) only moves bars onto their dots, fits the side
//! columns, and runs the switches.
//!
//! The grid's columns: one per side column ([`columns`]), the spine (year and month markers),
//! the events. Every element names its grid row and column inline. The document order is the
//! phone order: each row's marker and events, then what starts in that row.

use std::fmt::Write;

use super::esc;
use super::layout::{Layout, Marker, Place, columns};
use super::model::{Event, Items, Span, Timeline, Toggle, Track, short};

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

/// How a redacted text is drawn: a bar for the eye, a word for a screen reader. The text itself
/// is never written.
const REDACTED: &str =
    "<span class=\"tl-redact\" aria-hidden=\"true\"></span><span class=\"tl-sr\">redacted</span>";

/// `s` as HTML text, with every occurrence of `redact` drawn as a bar.
fn text(s: &str, redact: &Option<String>) -> String {
    match redact.as_deref().filter(|r| !r.is_empty()) {
        Some(r) => s.split(r).map(esc).collect::<Vec<_>>().join(REDACTED),
        None => esc(s),
    }
}

/// `s` for an attribute, with every occurrence of `redact` replaced by a word.
fn attr(s: &str, redact: &Option<String>) -> String {
    match redact.as_deref().filter(|r| !r.is_empty()) {
        Some(r) => esc(&s.replace(r, "[redacted]")),
        None => esc(s),
    }
}

/// A span's dates for people: `Jul – Sep 2015`, `Mar 2015 – Jan 2016`, `2012 – now`,
/// `until 2006`; years only when it hides its months.
pub(crate) fn range(s: &Span) -> String {
    range_open(s, "now")
}

/// [`range`], with `open` as the word for an ongoing end: `now` for a span, `present` for a
/// group, nothing (`2026 –`) for a group's child.
fn range_open(s: &Span, open: &str) -> String {
    let h = s.hide_month;
    match (s.from, s.to) {
        (Some(f), Some(t)) => {
            let (a, b) = (f.text(h), t.text(h));
            if a == b {
                a
            } else if let (false, true, Some(fm), Some(_), None, None) =
                (h, f.year == t.year, f.month, t.month, f.day, t.day)
            {
                format!("{} – {b}", short(fm))
            } else {
                format!("{a} – {b}")
            }
        }
        (Some(f), None) => format!("{} – {open}", f.text(h)).trim_end().to_string(),
        (None, Some(t)) => format!("until {}", t.text(h)),
        (None, None) => String::new(),
    }
}

/// The colour class for a dot with these visible tracks in it.
fn dot_class(t: &Timeline, tracks: &[usize]) -> String {
    let shown: Vec<&Track> = tracks
        .iter()
        .map(|&i| &t.tracks[i])
        .filter(|t| t.toggle.shown())
        .collect();
    match shown.as_slice() {
        [] => "tl-hollow".into(),
        [one] => format!("tl-c-{}", one.colour.name()),
        _ => "tl-c-multi".into(),
    }
}

fn hidden(track: &Track) -> &'static str {
    if track.toggle.shown() { "" } else { " hidden" }
}

/// The grid rows an item covers, for `grid-row`.
fn rows_of(p: Place) -> String {
    format!("{}/{}", p.top + 1, p.bottom + 2)
}

/// The anchors the script aligns a bar by.
fn anchors(p: Place, hand: Option<usize>) -> String {
    match hand {
        Some(h) => format!(" data-a=\"{h}\" data-b=\"{}\" data-hand=\"1\"", p.bottom),
        None => format!(" data-a=\"{}\" data-b=\"{}\"", p.top, p.bottom),
    }
}

/// Whether two labels say the same thing (case and outer spaces aside).
fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// A bar's label: its text, sublabel and dates, then the track's word for what it is (`kind`,
/// with its class); and the same as one line for `title`. The sublabel is left out when it
/// says what the word says.
fn label(s: &Span, kind: Option<(&str, &str)>) -> (String, String) {
    let r = match kind {
        Some(("gl", _)) => range_open(s, "present"),
        Some(("cl", _)) => range_open(s, ""),
        _ => range(s),
    };
    let sub = s
        .sublabel
        .as_deref()
        .filter(|sub| kind.is_none_or(|(_, k)| !same(sub, k)));
    let mut lab = format!("<span class=\"t\">{}</span>", text(&s.label, &s.redact));
    if let Some(sub) = sub {
        let _ = write!(lab, "<span class=\"sub\">{}</span>", text(sub, &s.redact));
    }
    if !r.is_empty() {
        let _ = write!(lab, "<span class=\"r\">{r}</span>");
    }
    if let Some((class, k)) = kind {
        let _ = write!(lab, "<span class=\"{class}\">{}</span>", text(k, &s.redact));
    }
    let mut title = attr(&s.label, &s.redact);
    if let Some(sub) = sub {
        let _ = write!(title, " · {}", attr(sub, &s.redact));
    }
    if !r.is_empty() {
        let _ = write!(title, " · {r}");
    }
    if let Some((_, k)) = kind {
        let _ = write!(title, " · {}", attr(k, &s.redact));
    }
    (lab, title)
}

/// The key: a label for each fixed track, a switch for each other one. Switches start
/// disabled; the script enables them.
fn key(t: &Timeline) -> String {
    let mut out = String::from("<div class=\"tl-keys\" role=\"group\" aria-label=\"Tracks\">");
    for track in &t.tracks {
        let (id, c, l) = (&track.id, track.colour.name(), esc(&track.label));
        match track.toggle {
            Toggle::Fixed => {
                let _ = write!(
                    out,
                    "<span class=\"tl-key fixed tl-c-{c}\" data-track=\"{id}\" data-colour=\"{c}\" title=\"Always shown\">{l}</span>"
                );
            }
            toggle => {
                let _ = write!(
                    out,
                    "<button type=\"button\" class=\"tl-key tl-c-{c}\" data-track=\"{id}\" data-colour=\"{c}\" aria-pressed=\"{}\" disabled>{l}</button>",
                    toggle.shown()
                );
            }
        }
    }
    out.push_str("</div>");
    out
}

fn event(track: &Track, e: &Event) -> String {
    let inner = format!(
        "<span class=\"t\">{}</span><time datetime=\"{}\">{}</time>",
        text(&e.title, &e.redact),
        e.date.iso(e.hide_month),
        e.date.text(e.hide_month)
    );
    let body = match &e.href {
        Some(h) => format!("<a href=\"{}\">{inner}</a>", esc(h)),
        None => format!("<span class=\"tl-ev\">{inner}</span>"),
    };
    format!(
        "<li class=\"tl-c-{}\" data-track=\"{}\"{}>{body}</li>",
        track.colour.name(),
        track.id,
        hidden(track)
    )
}

/// The whole fragment: `<section class="tl">` with the key (this crate's, or `own_key` when the
/// host page draws its own) and the grid.
pub(crate) fn fragment(t: &Timeline, own_key: Option<&str>) -> String {
    let layout = Layout::new(t);
    let rows = &layout.rows;
    let cols = columns(t);
    let n = cols.iter().flatten().max().map_or(0, |m| m + 1);
    let (spine, events_col) = (n + 1, n + 2);
    if rows.is_empty() {
        // Nothing dated (a timeline built in code and not validated): the key, an empty grid.
        let mut out = String::from("<section class=\"tl\" aria-label=\"Timeline\">");
        out.push_str(&own_key.map_or_else(|| key(t), str::to_string));
        out.push_str("<div class=\"tl-grid\" data-cols=\"0\"></div></section>");
        return out;
    }

    // What each row lists beside the spine.
    let mut listed: Vec<Vec<(i64, usize, &Event)>> = vec![Vec::new(); rows.len()];
    // What starts in each row, in the side columns, in the order it is written.
    let mut side: Vec<Vec<String>> = vec![Vec::new(); rows.len()];
    // The tracks with something starting in each row's side columns.
    let mut side_tracks: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    for (ti, track) in t.tracks.iter().enumerate() {
        let col = cols[ti].map_or(0, |c| c + 1);
        match &track.items {
            Items::Events(es) => {
                for e in es {
                    listed[layout.event_row(e.date)].push((e.date.key(), ti, e));
                }
            }
            Items::Spans { inside, spans } => {
                let parent = inside.as_ref().and_then(|p| {
                    t.tracks
                        .iter()
                        .find(|g| &g.id == p && matches!(g.items, Items::Groups(_)))
                });
                for s in spans {
                    let p = layout.place(s.from, s.to);
                    let (lab, title) = label(s, None);
                    let mut class = format!("tl-bar tl-span tl-c-{}", track.colour.name());
                    let mut extra = String::new();
                    if let Some(g) = parent {
                        class.push_str(" tl-nest tl-r");
                        if !g.toggle.shown() {
                            class.push_str(" tl-full");
                        }
                        let _ = write!(extra, " data-partner=\"{}\"", g.id);
                    }
                    if p.top == p.bottom {
                        class.push_str(" short");
                    }
                    side_tracks[p.bottom].push(ti);
                    side[p.bottom].push(format!(
                        "<div class=\"{class}\" data-track=\"{}\" data-col=\"{}\"{extra}{} title=\"{title}\" style=\"grid-row:{};grid-column:{col}\"{}><span class=\"lab\">{lab}</span></div>",
                        track.id,
                        col - 1,
                        anchors(p, p.hand),
                        rows_of(p),
                        hidden(track)
                    ));
                }
            }
            Items::Groups(gs) => {
                let nested = t.tracks.iter().find(
                    |s| matches!(&s.items, Items::Spans { inside: Some(i), .. } if i == &track.id),
                );
                let c = track.colour.name();
                for g in gs {
                    let s = &g.span;
                    let p = layout.place(s.from, s.to);
                    let solo = if g.children.is_empty() {
                        " tl-solo"
                    } else {
                        ""
                    };
                    let gap = if g.gap_label.is_some() { " tl-gap" } else { "" };
                    let mut html = format!(
                        "<div class=\"tl-ground{gap}{solo} tl-c-{c}\" data-track=\"{}\" aria-hidden=\"true\" style=\"grid-row:{};grid-column:{col}\"{}></div>",
                        track.id,
                        rows_of(p),
                        hidden(track)
                    );
                    if !g.children.is_empty() {
                        let _ = write!(
                            html,
                            "<span class=\"tl-edge tl-c-{c}\" data-track=\"{}\" aria-hidden=\"true\" style=\"grid-row:{};grid-column:{col}\"{}></span>",
                            track.id,
                            p.top + 1,
                            hidden(track)
                        );
                    }
                    let gl = track.group_label.as_deref();
                    let (lab, _) = label(s, gl.map(|l| ("gl", l)));
                    // The gap's name, unless the group's word or sublabel already says it.
                    let k = g
                        .gap_label
                        .as_ref()
                        .filter(|k| {
                            gl.is_none_or(|l| !same(k, l))
                                && s.sublabel.as_deref().is_none_or(|sub| !same(k, sub))
                        })
                        .map(|k| format!("<span class=\"k\">{}</span>", text(k, &s.redact)))
                        .unwrap_or_default();
                    let _ = write!(
                        html,
                        "<div class=\"tl-gfoot{gap}{solo} tl-c-{c}\" data-track=\"{}\" data-col=\"{}\" style=\"grid-row:{};grid-column:{col}\"{}><span class=\"lab\">{lab}{k}</span></div>",
                        track.id,
                        col - 1,
                        p.bottom + 1,
                        hidden(track)
                    );
                    side_tracks[p.bottom].push(ti);
                    side[p.bottom].push(html);
                    for child in &g.children {
                        // A child keeps its group's privacy: a group's hidden months are hidden in
                        // the dates its children inherit, and in theirs.
                        let cs = Span {
                            from: child.from.or(s.from),
                            to: child.to.or(s.to),
                            hide_month: child.hide_month || s.hide_month,
                            ..child.clone()
                        };
                        let cp = layout.place(cs.from, cs.to);
                        // A child hands over only to a month inside its group.
                        let hand = cp.hand.filter(|h| *h >= p.top);
                        let (lab, title) =
                            label(&cs, track.child_label.as_deref().map(|l| ("cl", l)));
                        let mut class = format!("tl-bar tl-child tl-c-{c}");
                        let mut extra = String::new();
                        if let Some(nt) = nested {
                            class.push_str(" tl-l");
                            if !nt.toggle.shown() {
                                class.push_str(" tl-full");
                            }
                            let _ = write!(extra, " data-partner=\"{}\"", nt.id);
                        }
                        if cp.top == cp.bottom {
                            class.push_str(" short");
                        }
                        side_tracks[cp.bottom].push(ti);
                        side[cp.bottom].push(format!(
                            "<div class=\"{class}\" data-track=\"{}\" data-col=\"{}\"{extra}{} title=\"{title}\" style=\"grid-row:{};grid-column:{col}\"{}><span class=\"lab\">{lab}</span></div>",
                            track.id,
                            col - 1,
                            anchors(cp, hand),
                            rows_of(cp),
                            hidden(track)
                        ));
                    }
                }
            }
        }
    }

    let mut widths = String::new();
    for c in 0..n {
        let shown = t
            .tracks
            .iter()
            .zip(&cols)
            .any(|(track, tc)| *tc == Some(c) && track.toggle.shown());
        let _ = write!(
            widths,
            "var(--tl-w{c},{}) ",
            if shown { "14rem" } else { "0px" }
        );
    }
    let mut out = String::from("<section class=\"tl\" aria-label=\"Timeline\">");
    match own_key {
        Some(k) => out.push_str(k),
        None => out.push_str(&key(t)),
    }
    let _ = write!(
        out,
        "<div class=\"tl-grid\" data-cols=\"{n}\" style=\"grid-template-columns:{widths}var(--tl-spine) minmax(0,1fr)\">"
    );
    if !rows.is_empty() {
        let _ = write!(
            out,
            "<span class=\"tl-rail\" aria-hidden=\"true\" style=\"grid-row:1/{};grid-column:{spine}\"></span>",
            rows.len() + 1
        );
    }
    for (i, row) in rows.iter().enumerate() {
        let r = i + 1;
        match row.marker {
            Marker::Year(y) => {
                let _ = write!(
                    out,
                    "<h2 class=\"tl-year\" data-r=\"{i}\" style=\"grid-row:{r};grid-column:{spine}/span 2\"><i class=\"tl-dot\" aria-hidden=\"true\"></i>{y}</h2>"
                );
            }
            Marker::Month { month, label } => {
                let ids = |ts: &[usize]| {
                    let mut v: Vec<&str> = ts.iter().map(|&ti| t.tracks[ti].id.as_str()).collect();
                    v.dedup();
                    v.join(" ")
                };
                let shown = |ts: &[usize]| ts.iter().any(|&ti| t.tracks[ti].toggle.shown());
                let mut ev: Vec<usize> = listed[i].iter().map(|(_, ti, _)| *ti).collect();
                ev.sort_unstable();
                ev.dedup();
                let mut sd = side_tracks[i].clone();
                sd.sort_unstable();
                sd.dedup();
                // A month only a hidden track marks is left out; its line points to what it
                // holds: right to the events, left to what starts in the side columns.
                let mut class = String::new();
                if !shown(&row.tracks) {
                    class.push_str(" tl-off");
                }
                if shown(&ev) {
                    class.push_str(" tl-to-ev");
                }
                if shown(&sd) {
                    class.push_str(" tl-to-side");
                }
                let name = match (month, label) {
                    (Some(m), true) => format!(
                        "<span>{}</span>",
                        MONTHS.get(usize::from(m).wrapping_sub(1)).unwrap_or(&"?")
                    ),
                    _ => String::new(),
                };
                if name.is_empty() {
                    class.push_str(" tl-quiet");
                }
                let _ = write!(
                    out,
                    "<div class=\"tl-month{class}\" data-r=\"{i}\" data-tracks=\"{}\" data-ev=\"{}\" data-side=\"{}\" style=\"grid-row:{r};grid-column:{spine}\"><i class=\"tl-dot {}\" aria-hidden=\"true\"></i>{name}</div>",
                    ids(&row.tracks),
                    ids(&ev),
                    ids(&sd),
                    dot_class(t, &row.tracks)
                );
            }
        }
        let list = &mut listed[i];
        if !list.is_empty() {
            list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            let _ = write!(
                out,
                "<ul class=\"tl-events\" style=\"grid-row:{r};grid-column:{events_col}\">"
            );
            for (_, ti, e) in list.iter() {
                out.push_str(&event(&t.tracks[*ti], e));
            }
            out.push_str("</ul>");
        }
        for item in &side[i] {
            out.push_str(item);
        }
    }
    out.push_str("</div></section>");
    out
}
