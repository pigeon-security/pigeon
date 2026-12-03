//! The pages, as Rust functions: the frame (head and footer), the page from [`Index`] (the
//! hero with its typed headline and dots, the quotes, the outcomes and timeline, the list
//! before starting, the steps, the tiles, the story and the closing), and the 404 page. Every text
//! is escaped, every link was checked when the content was parsed, and nothing here writes a
//! script or an event handler.

use super::content::{
    Before, Closing, Contact, Excuse, Familiar, Features, Hero, Index, Link, Outcomes, Step,
    StepVisual, Steps, Story, TileVisual, Timeline,
};
use super::site::Settings;
use super::{Family, Rng, dots, esc, typing};

/// What every page reads.
pub struct Site<'a> {
    /// The settings.
    pub settings: &'a Settings,
    /// The template family, which decides how the hero's dots move.
    pub family: Family,
    /// The stylesheet's URL, with its `?v=`.
    pub css_href: String,
}

/// The arrow after a link that leaves the site.
const OUT: &str =
    "<span aria-hidden=\"true\"> ↗</span><span class=\"sr\"> (opens in a new tab)</span>";

fn outward(link: &str) -> bool {
    let l = link.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

fn footer(s: &Settings) -> String {
    let Some(f) = &s.footer else {
        return String::new();
    };
    // The line switches to its second wording when pressed, and back: a checkbox and its
    // label, no script.
    let line = match &f.alternate {
        Some(alt) => format!(
            "<input type=\"checkbox\" id=\"who\" class=\"who\"><label for=\"who\" class=\"copy\"><span class=\"t1\">{}</span><span class=\"t2\">{}</span></label>",
            esc(&f.text),
            esc(alt)
        ),
        None => format!("<span class=\"copy\">{}</span>", esc(&f.text)),
    };
    let link = f
        .link
        .as_ref()
        .map(|l| {
            if outward(&l.url) {
                format!(
                    " <a class=\"ext\" href=\"{}\" target=\"_blank\" rel=\"noopener\">{}{OUT}</a>",
                    esc(&l.url),
                    esc(&l.title)
                )
            } else {
                format!(
                    " <a class=\"ext\" href=\"{}\">{}</a>",
                    esc(&l.url),
                    esc(&l.title)
                )
            }
        })
        .unwrap_or_default();
    format!(
        "<footer class=\"foot\"><div class=\"wrap\"><p class=\"cline\">{line}{link}</p></div></footer>\n"
    )
}

/// The frame around `content`, with `style` (the page's own keyframes) in the head.
fn frame(site: &Site<'_>, title: &str, description: &str, style: &str, content: &str) -> String {
    let style = if style.is_empty() {
        String::new()
    } else {
        format!("<style>\n{style}</style>\n")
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
<link rel="stylesheet" href="{css}">
{style}</head><body>
<main class="wrap" id="main">
{content}</main>
{footer}</body></html>
"##,
        description = esc(description),
        title = esc(title),
        css = esc(&site.css_href),
        footer = footer(site.settings),
    )
}

/// `text` with each newline as a line break that only wide screens keep.
fn breaks(text: &str) -> String {
    text.split('\n')
        .map(esc)
        .collect::<Vec<_>>()
        .join("<br class=\"wbr\">")
}

/// A `mailto:` link's subject, percent-encoded.
fn subject(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn contact(c: &Contact) -> String {
    let href = match &c.subject {
        Some(s) => format!("mailto:{}?subject={}", c.email, subject(s)),
        None => format!("mailto:{}", c.email),
    };
    format!(
        "<a class=\"btn mail\" href=\"{}\">{} <span class=\"addr\">{}</span></a>",
        esc(&href),
        esc(&c.label),
        esc(&c.email)
    )
}

fn hero(h: &Hero, family: Family, rng: &mut Rng) -> (String, String) {
    let order = typing::order(&h.words, h.last_word.as_deref(), rng);
    let slot = typing::slot(&order);
    let mut head = String::new();
    let last = h.lines.len().saturating_sub(1);
    for (i, line) in h.lines.iter().enumerate() {
        if i < last {
            head.push_str(&format!("<span class=\"l1\">{}</span><br>", esc(line)));
        } else {
            head.push_str(&format!("{} <span class=\"mbr\"></span>", esc(line)));
        }
    }
    head.push_str(&slot.html);
    // `fly@1` 1.1.0: the wordmark's ending in the accent (`branding@1` refuses the field).
    let accent = match (family, h.accent()) {
        (Family::Fly, Some(a)) => format!("<span class=\"wm-accent\">{}</span>", esc(a)),
        _ => String::new(),
    };
    let mut out = format!(
        "<div class=\"mast\"><div class=\"field\">{}</div><div class=\"pitch\">\n<div class=\"brandrow\"><span class=\"pmark\"><img src=\"/mark/head.webp\" alt=\"\" width=\"64\" height=\"64\"></span><span class=\"wm\">{}{accent}</span></div>\n<h1 class=\"head\">{head}</h1>\n",
        dots::svg(rng, family),
        esc(&h.wordmark),
    );
    if !h.intro.is_empty() {
        out.push_str("<p class=\"bio\">");
        for (i, p) in h.intro.iter().enumerate() {
            let class = if i == 0 { "bio1" } else { "bio2" };
            out.push_str(&format!("<span class=\"{class}\">{}</span>", breaks(p)));
        }
        out.push_str("</p>\n");
    }
    let status = h
        .status
        .as_ref()
        .map(|s| format!("<span class=\"invite\">{}</span>", esc(s)));
    let mail = h.contact.as_ref().map(|c| contact(c.get_ref()));
    if status.is_some() || mail.is_some() {
        out.push_str("<div class=\"row cta\">");
        out.push_str(status.as_deref().unwrap_or_default());
        if status.is_some() && mail.is_some() {
            out.push_str("<span class=\"sep\" aria-hidden=\"true\">•</span>");
        }
        out.push_str(mail.as_deref().unwrap_or_default());
        out.push_str("</div>\n");
    }
    out.push_str("</div></div>\n");
    (out, slot.css)
}

/// The three colours a picture cycles through, as classes.
const HUES: [&str; 3] = ["o", "g", "a"];

fn tile_visual(v: &TileVisual) -> String {
    match v {
        TileVisual::Merge {
            label,
            sources,
            caption,
        } => {
            let n = sources.len();
            let mut s = format!(
                "<svg viewBox=\"0 0 240 96\" role=\"img\" aria-label=\"{}\">",
                esc(label)
            );
            for (i, name) in sources.iter().enumerate() {
                let y = if n == 1 {
                    48.0
                } else {
                    18.0 + 60.0 * i as f64 / (n - 1) as f64
                };
                let hue = HUES[i % 3];
                let path = if (y - 48.0).abs() < 0.5 {
                    "M8 48 H122".to_string()
                } else {
                    format!("M8 {y} H70 C96 {y} 96 48 122 48", y = trim(y))
                };
                s.push_str(&format!(
                    "<path class=\"s-{hue}\" d=\"{path}\"/><text class=\"fl\" x=\"8\" y=\"{}\">{}</text>",
                    trim(y - 5.0),
                    esc(name)
                ));
            }
            s.push_str("<line class=\"sp\" x1=\"122\" y1=\"48\" x2=\"232\" y2=\"48\"/>");
            for k in 0..5 {
                s.push_str(&format!(
                    "<circle class=\"d-{}\" cx=\"{}\" cy=\"48\" r=\"3.5\"/>",
                    HUES[k % 3],
                    140 + 18 * k
                ));
            }
            s.push_str(&format!(
                "<text class=\"fl\" x=\"140\" y=\"70\">{}</text></svg>",
                esc(caption)
            ));
            s
        }
        TileVisual::Search {
            query,
            matches,
            types,
        } => {
            let cells: String = types
                .iter()
                .map(|t| format!("<span><b>{}</b>{}</span>", esc(&t.label), esc(&t.count)))
                .collect();
            format!(
                "<div class=\"find\"><div class=\"srch\"><span class=\"q\">{}</span><span class=\"n\">{}</span></div><div class=\"types\" style=\"--n:{}\">{cells}</div></div>",
                esc(query),
                esc(matches),
                types.len()
            )
        }
        TileVisual::Anomaly {
            label,
            values,
            note,
        } => {
            let max = values.iter().cloned().fold(0.0_f64, f64::max).max(1e-9);
            let mut sorted = values.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let median = sorted[sorted.len() / 2];
            let n = values.len() as f64;
            let pitch = 223.0 / n;
            let width = (pitch * 0.6).max(2.0);
            let mut s = format!(
                "<svg viewBox=\"0 0 240 96\" role=\"img\" aria-label=\"{}\"><rect class=\"band2\" x=\"8\" y=\"44\" width=\"224\" height=\"20\"/>",
                esc(label)
            );
            let mut peak = 0usize;
            for (i, v) in values.iter().enumerate() {
                if *v > values[peak] {
                    peak = i;
                }
                let h = (v / max * 70.0).max(6.0);
                let hot = *v > median * 2.0 && *v > 0.0;
                s.push_str(&format!(
                    "<rect class=\"bar{}\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"1.5\"/>",
                    if hot { " hot" } else { "" },
                    trim(10.0 + i as f64 * pitch),
                    trim(88.0 - h),
                    trim(width),
                    trim(h)
                ));
            }
            let x = (10.0 + peak as f64 * pitch + width + 8.0).min(170.0);
            s.push_str(&format!(
                "<text class=\"fl o\" x=\"{}\" y=\"12\">{}</text></svg>",
                trim(x),
                esc(note)
            ));
            s
        }
        TileVisual::Layering {
            label,
            lanes,
            from,
            to,
            skimmed,
        } => {
            let mut s = format!(
                "<svg viewBox=\"0 0 240 96\" role=\"img\" aria-label=\"{}\">",
                esc(label)
            );
            for (i, lane) in lanes.iter().enumerate() {
                let y = 16 + 26 * i;
                s.push_str(&format!(
                    "<line class=\"ln2\" x1=\"40\" y1=\"{y}\" x2=\"232\" y2=\"{y}\"/><text class=\"fl\" x=\"0\" y=\"{}\">{}</text>",
                    y + 3,
                    esc(lane)
                ));
            }
            s.push_str(&format!(
                "<path class=\"mny\" d=\"M44 16 H70 V42 H96 V68 H140 V42 H170 V16 H226\"/><path class=\"skm\" d=\"M118 68 V90 H150\"/><text class=\"fl o\" x=\"154\" y=\"92\">{}</text><text class=\"fl a\" x=\"44\" y=\"10\">{}</text><text class=\"fl a\" x=\"190\" y=\"10\">{}</text></svg>",
                esc(skimmed),
                esc(from),
                esc(to)
            ));
            s
        }
        TileVisual::Log { entries } => {
            let items: String = entries
                .iter()
                .map(|e| {
                    format!(
                        "<li><span>{}</span>{}<em{}>{}</em></li>",
                        esc(&e.time),
                        esc(&e.text),
                        if e.done { " class=\"ok\"" } else { "" },
                        esc(&e.status)
                    )
                })
                .collect();
            format!("<ol class=\"log\">{items}</ol>")
        }
        TileVisual::Vault { title, chips } => {
            let chips: String = chips
                .iter()
                .map(|c| format!("<span class=\"chip live\">{}</span>", esc(c)))
                .collect();
            format!(
                "<div class=\"vault\"><span class=\"who\"><img src=\"/mark/head.webp\" alt=\"\" width=\"22\" height=\"22\">{}</span><div class=\"row\">{chips}</div></div>",
                esc(title)
            )
        }
        TileVisual::Excuses {
            label,
            cap,
            cap_label,
            access,
            before,
            after,
            excuses,
        } => excuses_svg(
            label,
            *cap,
            cap_label,
            access.as_deref(),
            before,
            after,
            excuses,
        ),
    }
}

/// The width of `text` in the pictures' 9px monospace labels, roughly.
fn label_width(text: &str) -> f64 {
    text.chars().count() as f64 * 5.4
}

/// Monthly bars, grey before the turning point and pink after, each excuse's extra amount
/// stacked on its month in its own colour, a dashed line at the cap, and the excuses in a
/// legend underneath. Drawn 300 wide, to fill a tile.
fn excuses_svg(
    label: &str,
    cap: f64,
    cap_label: &str,
    access: Option<&str>,
    before: &[f64],
    after: &[f64],
    excuses: &[Excuse],
) -> String {
    const W: f64 = 300.0;
    const BASE: f64 = 74.0;
    // The cap sits 56 units above the baseline unless a bar reaches past the top margin.
    let extra = |k: usize| excuses.iter().find(|e| e.month == k + 1);
    let tallest = before
        .iter()
        .copied()
        .chain(
            after
                .iter()
                .enumerate()
                .map(|(k, v)| v + extra(k).map_or(0.0, |e| e.amount)),
        )
        .fold(0.0_f64, f64::max);
    let mut scale = 56.0 / cap;
    if tallest * scale > 68.0 {
        scale = 68.0 / tallest;
    }
    let cap_y = BASE - cap * scale;
    let n = (before.len() + after.len()) as f64;
    let x0 = 6.0;
    let step = (W - x0 - 4.0) / n;
    let bar = step * 0.62;
    let mut s = format!(
        "<svg viewBox=\"0 0 300 96\" role=\"img\" aria-label=\"{}\"><line class=\"cap\" x1=\"4\" y1=\"{y}\" x2=\"296\" y2=\"{y}\"/><text class=\"fl\" x=\"4\" y=\"{}\">{}</text>",
        esc(label),
        trim(cap_y - 4.0),
        esc(cap_label),
        y = trim(cap_y),
    );
    let mut notes = String::new();
    for (i, v) in before.iter().chain(after).enumerate() {
        let x = x0 + i as f64 * step;
        let h = v * scale;
        let class = if i < before.len() { "bar" } else { "d-a" };
        s.push_str(&format!(
            "<rect class=\"{class}\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"1.5\"/>",
            trim(x),
            trim(BASE - h),
            trim(bar),
            trim(h)
        ));
        let Some(k) = i.checked_sub(before.len()) else {
            continue;
        };
        let Some((hue, e)) = excuses.iter().enumerate().find(|(_, e)| e.month == k + 1) else {
            continue;
        };
        let eh = e.amount * scale;
        let top = BASE - h - 1.5 - eh;
        s.push_str(&format!(
            "<rect class=\"x{}\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"1.5\"/>",
            hue + 1,
            trim(x),
            trim(top),
            trim(bar),
            trim(eh)
        ));
        if let Some(note) = &e.note {
            // Beside the top of the bar: to its left when the label fits there, else its right.
            let y = top.max(6.0) + 3.0;
            if label_width(note) + 12.0 < x {
                notes.push_str(&format!(
                    "<line class=\"lead\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/><text class=\"fl note\" x=\"{}\" y=\"{}\" text-anchor=\"end\">{}</text>",
                    trim(x - 7.0),
                    trim(y),
                    trim(x - 2.0),
                    trim(y),
                    trim(x - 9.0),
                    trim(y + 3.0),
                    esc(note)
                ));
            } else {
                notes.push_str(&format!(
                    "<line class=\"lead\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/><text class=\"fl note\" x=\"{}\" y=\"{}\">{}</text>",
                    trim(x + bar + 2.0),
                    trim(y),
                    trim(x + bar + 7.0),
                    trim(y),
                    trim(x + bar + 9.0),
                    trim(y + 3.0),
                    esc(note)
                ));
            }
        }
    }
    if !before.is_empty() {
        let sx = x0 + before.len() as f64 * step - (step - bar) / 2.0;
        s.push_str(&format!(
            "<line class=\"ln2\" x1=\"{x}\" y1=\"{}\" x2=\"{x}\" y2=\"{}\"/>",
            trim(cap_y + 3.0),
            trim(BASE),
            x = trim(sx)
        ));
        if let Some(a) = access {
            s.push_str(&format!(
                "<text class=\"fl\" x=\"{}\" y=\"{}\" text-anchor=\"end\">{}</text>",
                trim(sx - 4.0),
                trim((cap_y + BASE) / 2.0 + 6.0),
                esc(a)
            ));
        }
    }
    s.push_str(&format!(
        "<line class=\"sp\" x1=\"4\" y1=\"{y}\" x2=\"296\" y2=\"{y}\"/>",
        y = trim(BASE + 0.5)
    ));
    s.push_str(&notes);
    let mut lx = 4.0;
    for (hue, e) in excuses.iter().enumerate() {
        s.push_str(&format!(
            "<rect class=\"x{}\" x=\"{}\" y=\"84.5\" width=\"7\" height=\"7\" rx=\"1.5\"/><text class=\"fl ink\" x=\"{}\" y=\"91\">{}</text>",
            hue + 1,
            trim(lx),
            trim(lx + 10.0),
            esc(&e.text)
        ));
        lx += 10.0 + label_width(&e.text) + 8.0;
    }
    s.push_str("</svg>");
    s
}

/// A number with at most two decimals and no trailing zeros.
fn trim(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn features(f: &Features) -> String {
    let mut out = format!(
        "<section class=\"feats\" aria-labelledby=\"feats-h\">\n<div class=\"sechd\"><span class=\"label\">{}</span><h2 id=\"feats-h\">{}</h2></div>\n<div class=\"fgrid\">\n",
        esc(&f.label),
        esc(&f.title)
    );
    for t in &f.tiles {
        let t = t.get_ref();
        out.push_str(&format!(
            "<article class=\"ft\"><div class=\"fv\">{}</div><h3>{}</h3><p>{}</p></article>\n",
            tile_visual(&t.visual),
            esc(&t.title),
            esc(&t.text)
        ));
    }
    out.push_str("</div>\n</section>\n");
    out
}

fn step_visual(v: &StepVisual) -> String {
    match v {
        StepVisual::Setup {
            apps,
            more,
            ask,
            checks,
            note,
        } => {
            let mut via: String = apps
                .iter()
                .map(|a| format!("<span>{}</span>", esc(a)))
                .collect();
            if let Some(m) = more {
                via.push_str(&format!("<span class=\"any\">{}</span>", esc(m)));
            }
            let checks: String = checks
                .iter()
                .map(|c| {
                    format!(
                        "<li><span class=\"ok\" aria-hidden=\"true\">✓</span><div><b>{}</b><span>{}</span></div></li>",
                        esc(&c.title),
                        esc(&c.text)
                    )
                })
                .collect();
            let note = note
                .as_ref()
                .map(|n| format!("<span class=\"s0note\">{}</span>", esc(n)))
                .unwrap_or_default();
            format!(
                "<div class=\"s0card\"><div class=\"s0ask\"><span class=\"via\">{via}</span><span class=\"bub me\">{}</span></div><ol class=\"setup\">{checks}</ol>{note}</div>",
                esc(ask)
            )
        }
        StepVisual::Files { files, caption } => {
            let pile: String = files
                .iter()
                .map(|f| {
                    format!(
                        "<span class=\"f\"><i>{}</i>{}</span>",
                        esc(&f.kind),
                        esc(&f.name)
                    )
                })
                .collect();
            format!(
                "<div class=\"drop\"><div class=\"pile\">{pile}</div><span class=\"dz\">{}</span></div>",
                esc(caption)
            )
        }
        StepVisual::Chat {
            ask,
            answer,
            rows,
            more,
            checked_label,
            checked,
            next,
        } => {
            let mut flags: String = rows
                .iter()
                .map(|r| {
                    let why: String = r
                        .flags
                        .iter()
                        .map(|f| format!("<em>{}</em>", esc(f)))
                        .collect();
                    format!(
                        "<li><span class=\"d\">{}</span><span class=\"t\">{}</span><span class=\"a\">{}</span>{why}</li>",
                        esc(&r.date),
                        esc(&r.text),
                        esc(&r.amount)
                    )
                })
                .collect();
            if let Some(m) = more {
                flags.push_str(&format!("<li class=\"more\">{}</li>", esc(m)));
            }
            let mut out = format!(
                "<div class=\"mchat\"><span class=\"bub me\">{}</span><div class=\"bub ai sus\"><b>{}</b><ol class=\"flags\">{flags}</ol>",
                esc(ask),
                esc(answer)
            );
            if !checked.is_empty() {
                out.push_str("<div class=\"sig\">");
                if let Some(l) = checked_label {
                    out.push_str(&format!("<span class=\"label\">{}</span>", esc(l)));
                }
                for c in checked {
                    out.push_str(&format!("<span class=\"src\">{}</span>", esc(c)));
                }
                out.push_str("</div>");
            }
            if !next.is_empty() {
                out.push_str("<div class=\"next\">");
                for n in next {
                    out.push_str(&format!("<span>{}</span>", esc(n)));
                }
                out.push_str("</div>");
            }
            out.push_str("</div></div>");
            out
        }
        StepVisual::Report {
            title,
            tag,
            rows,
            sources,
        } => {
            let tag = tag
                .as_ref()
                .map(|t| format!("<span class=\"src\">{}</span>", esc(t)))
                .unwrap_or_default();
            let mut out = format!(
                "<div class=\"mrep\"><div class=\"mh\"><b>{}</b>{tag}</div>",
                esc(title)
            );
            for r in rows {
                out.push_str(&format!(
                    "<div class=\"mr\"><span>{}</span>{}<sup>{}</sup></div>",
                    esc(&r.date),
                    esc(&r.text),
                    esc(&r.reference)
                ));
            }
            if !sources.is_empty() {
                out.push_str("<div class=\"evs\">");
                for s in sources {
                    out.push_str(&format!(
                        "<span><sup>{}</sup>{}</span>",
                        esc(&s.reference),
                        esc(&s.text)
                    ));
                }
                out.push_str("</div>");
            }
            out.push_str("</div>");
            out
        }
    }
}

/// A step's picture in its frame, or nothing for a text-only step.
fn step_frame(v: Option<&StepVisual>) -> String {
    v.map(|v| format!("<div class=\"fv\">{}</div>", step_visual(v)))
        .unwrap_or_default()
}

fn wide_step(s: &Step) -> String {
    format!(
        "<div class=\"step0\"><span class=\"num\">{}</span><div class=\"s0copy\"><h3>{}</h3><p>{}</p></div>{}</div>\n",
        esc(&s.number),
        esc(&s.title),
        esc(&s.text),
        step_frame(s.visual.as_ref())
    )
}

fn steps(s: &Steps) -> String {
    let mut out = format!(
        "<section class=\"how\" aria-labelledby=\"how-h\">\n<div class=\"sechd\"><span class=\"label\">{}</span><h2 id=\"how-h\">{}</h2></div>\n",
        esc(&s.label),
        esc(&s.title)
    );
    let (wide, rest): (Vec<&Step>, Vec<&Step>) =
        s.items.iter().map(|i| i.get_ref()).partition(|i| i.wide);
    for w in wide {
        out.push_str(&wide_step(w));
    }
    if !rest.is_empty() {
        // Steps with no picture at all lay out as text: number, heading, paragraph.
        let lite = if rest.iter().all(|st| st.visual.is_none()) {
            " lite"
        } else {
            ""
        };
        out.push_str(&format!(
            "<ol class=\"steps3{lite}\" style=\"--n:{}\">\n",
            rest.len()
        ));
        for st in rest {
            out.push_str(&format!(
                "<li><span class=\"num\">{}</span>{}<h3>{}</h3><p>{}</p></li>\n",
                esc(&st.number),
                step_frame(st.visual.as_ref()),
                esc(&st.title),
                esc(&st.text)
            ));
        }
        out.push_str("</ol>\n");
    }
    out.push_str("</section>\n");
    out
}

/// A section heading: the small label over the heading.
fn sechd(label: &str, id: &str, title: &str) -> String {
    format!(
        "<div class=\"sechd\"><span class=\"label\">{}</span><h2 id=\"{id}\">{}</h2></div>\n",
        esc(label),
        esc(title)
    )
}

/// A link, marked when it leaves the site.
fn link(l: &Link) -> String {
    if outward(&l.url) {
        format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noopener\">{}{OUT}</a>",
            esc(&l.url),
            esc(&l.title)
        )
    } else {
        format!("<a href=\"{}\">{}</a>", esc(&l.url), esc(&l.title))
    }
}

fn familiar(f: &Familiar) -> String {
    let quotes: String = f
        .quotes
        .iter()
        .map(|q| format!("<blockquote class=\"qt\">“{}”</blockquote>\n", esc(q)))
        .collect();
    let mut out = format!(
        "<section class=\"fam\" aria-labelledby=\"fam-h\">\n{}<div class=\"qgrid\">\n{quotes}</div>\n",
        sechd(&f.label, "fam-h", &f.title)
    );
    if f.note_lead.is_some() || f.note.is_some() {
        out.push_str("<p class=\"famnote\">");
        if let Some(l) = &f.note_lead {
            out.push_str(&format!("<b>{}</b>", esc(l)));
        }
        if let Some(n) = &f.note {
            if f.note_lead.is_some() {
                out.push(' ');
            }
            out.push_str(&esc(n));
        }
        out.push_str("</p>\n");
    }
    out.push_str("</section>\n");
    out
}

fn timeline(t: &Timeline) -> String {
    let tag = t
        .tag
        .as_ref()
        .map(|g| format!("<span>{}</span>", esc(g)))
        .unwrap_or_default();
    let events: String = t
        .events
        .iter()
        .map(|e| {
            let flag = e
                .flag
                .as_ref()
                .map(|f| format!("<span class=\"flagc\">{}</span>", esc(f)))
                .unwrap_or_default();
            format!(
                "<li class=\"ev{}\"><span class=\"d\">{}</span><span class=\"dot\"></span><div><div class=\"t\">{}</div><div class=\"s\"><span class=\"src\">{}</span>{flag}</div></div></li>\n",
                if e.flag.is_some() { " flag" } else { "" },
                esc(&e.date),
                esc(&e.text),
                esc(&e.source)
            )
        })
        .collect();
    format!(
        "<div class=\"fv\"><div class=\"tl\"><div class=\"tlhd\"><b>{}</b>{tag}</div>\n<ol class=\"tlist\">\n{events}</ol></div></div>\n",
        esc(&t.title)
    )
}

fn outcomes(o: &Outcomes) -> String {
    let items: String = o
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            format!(
                "<div class=\"out\"><span class=\"ic\">{}</span><div><h3>{}</h3><p>{}</p></div></div>\n",
                i + 1,
                esc(&it.title),
                esc(&it.text)
            )
        })
        .collect();
    let (solo, side) = match &o.timeline {
        Some(t) => ("", timeline(t)),
        None => (" solo", String::new()),
    };
    format!(
        "<section class=\"get\" aria-labelledby=\"get-h\">\n{}<div class=\"getgrid{solo}\">\n<div class=\"outs\">\n{items}</div>\n{side}</div>\n</section>\n",
        sechd(&o.label, "get-h", &o.title)
    )
}

fn before(b: &Before) -> String {
    let items: String = b
        .items
        .iter()
        .map(|p| {
            let mut li = format!("<li><b>{}</b>", esc(&p.lead));
            if let Some(t) = &p.text {
                li.push_str(&format!(" {}", esc(t)));
            }
            if let Some(l) = &p.link {
                li.push(' ');
                li.push_str(&link(l));
            }
            li.push_str("</li>");
            li
        })
        .collect();
    format!(
        "<section class=\"safeband\" aria-labelledby=\"safe-h\"><div class=\"safe\"><h2 id=\"safe-h\">{}</h2><ul class=\"safelist\">{items}</ul></div></section>\n",
        esc(&b.title)
    )
}

fn story(s: &Story) -> String {
    let mut paras = String::new();
    for (i, p) in s.paragraphs.iter().enumerate() {
        let photo = s
            .photo
            .as_ref()
            .filter(|ph| ph.paragraph == i + 1)
            .map(|ph| {
                format!(
                    "<img class=\"storyimg\" src=\"{}\" alt=\"{}\" width=\"128\" height=\"160\">",
                    esc(&ph.src),
                    esc(&ph.alt)
                )
            })
            .unwrap_or_default();
        paras.push_str(&format!("<p>{photo}{}</p>", esc(p)));
    }
    let sig = s
        .signature
        .as_ref()
        .map(|n| format!("<div class=\"byline\">{}</div>", esc(n)))
        .unwrap_or_default();
    format!(
        "<article class=\"story\" aria-labelledby=\"story-h\"><h2 id=\"story-h\">{}</h2><div class=\"tell\">{paras}</div>{sig}</article>\n",
        esc(&s.title)
    )
}

fn closing(c: &Closing, tag: &str, family: Family) -> String {
    let mut mail = c.contact.as_ref().map(contact).unwrap_or_default();
    // `fly@1` 1.2.0: the note after the button, past a `•`, in one row that wraps the note onto
    // its own line (and hides the `•`) when narrow (`branding@1` refuses the field).
    if let (Family::Fly, Some(n)) = (family, c.note()) {
        let sep = if mail.is_empty() {
            ""
        } else {
            "<span class=\"mailsep\" aria-hidden=\"true\">•</span>"
        };
        mail = format!(
            "<div class=\"mailrow\">{mail}{sep}<span class=\"mailnote\">{}</span></div>",
            esc(n)
        );
    }
    format!(
        "<{tag} class=\"closer\" aria-labelledby=\"close-h\"><div class=\"box\"><div><h2 id=\"close-h\">{}</h2><p>{}</p></div>{mail}</div></{tag}>\n",
        esc(&c.title),
        esc(&c.text)
    )
}

/// The page's end: the story beside the closing invitation, or whichever there is.
fn end(s: Option<&Story>, c: Option<&Closing>, family: Family) -> String {
    match (s, c) {
        (Some(s), Some(c)) => format!(
            "<section class=\"endband\">\n{}{}</section>\n",
            story(s),
            closing(c, "aside", family)
        ),
        (Some(s), None) => format!("<section class=\"endband solo\">\n{}</section>\n", story(s)),
        (None, Some(c)) => closing(c, "section", family),
        (None, None) => String::new(),
    }
}

/// The page, with its typed word and dots drawn from `seed`.
pub fn index(site: &Site<'_>, index: &Index, seed: u64) -> String {
    let mut rng = Rng::new(seed);
    let (mut content, style) = hero(&index.hero, site.family, &mut rng);
    if let Some(f) = &index.familiar {
        content.push_str(&familiar(f.get_ref()));
    }
    if let Some(o) = &index.outcomes {
        content.push_str(&outcomes(o.get_ref()));
    }
    if let Some(b) = &index.before {
        content.push_str(&before(b.get_ref()));
    }
    if let Some(s) = &index.steps {
        content.push_str(&steps(s));
    }
    if let Some(f) = &index.features {
        content.push_str(&features(f));
    }
    content.push_str(&end(
        index.story.as_ref().map(|s| s.get_ref()),
        index.closing.as_ref().map(|c| c.get_ref()),
        site.family,
    ));
    let s = site.settings;
    frame(site, &s.title, &s.description, &style, &content)
}

/// The 404 page.
pub fn not_found(site: &Site<'_>) -> String {
    let s = site.settings;
    let content = "<div class=\"lost\"><span class=\"label\">Not found</span><h1>Page not found</h1><p>There is nothing at this address. <a href=\"/\">Go to the home page</a>.</p></div>\n";
    frame(
        site,
        &format!("Not found · {}", s.title),
        &s.description,
        "",
        content,
    )
}
