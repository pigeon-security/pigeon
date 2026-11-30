//! The pages, as Rust functions: the frame (head and footer), the page from [`Index`] (the
//! hero with its typed headline and dots, the tiles, the steps), and the 404 page. Every text
//! is escaped, every link was checked when the content was parsed, and nothing here writes a
//! script or an event handler.

use super::content::{Contact, Features, Hero, Index, Step, StepVisual, Steps, TileVisual};
use super::site::Settings;
use super::{Rng, dots, esc, typing};

/// What every page reads.
pub struct Site<'a> {
    /// The settings.
    pub settings: &'a Settings,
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

fn hero(h: &Hero, rng: &mut Rng) -> (String, String) {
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
    let mut out = format!(
        "<div class=\"mast\"><div class=\"field\">{}</div><div class=\"pitch\">\n<div class=\"brandrow\"><span class=\"pmark\"><img src=\"/mark/head.webp\" alt=\"\" width=\"64\" height=\"64\"></span><span class=\"wm\">{}</span></div>\n<h1 class=\"head\">{head}</h1>\n",
        dots::svg(rng),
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
    }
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

fn wide_step(s: &Step) -> String {
    format!(
        "<div class=\"step0\"><span class=\"num\">{}</span><div class=\"s0copy\"><h3>{}</h3><p>{}</p></div><div class=\"fv\">{}</div></div>\n",
        esc(&s.number),
        esc(&s.title),
        esc(&s.text),
        step_visual(&s.visual)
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
        out.push_str(&format!(
            "<ol class=\"steps3\" style=\"--n:{}\">\n",
            rest.len()
        ));
        for st in rest {
            out.push_str(&format!(
                "<li><span class=\"num\">{}</span><div class=\"fv\">{}</div><h3>{}</h3><p>{}</p></li>\n",
                esc(&st.number),
                step_visual(&st.visual),
                esc(&st.title),
                esc(&st.text)
            ));
        }
        out.push_str("</ol>\n");
    }
    out.push_str("</section>\n");
    out
}

/// The page, with its typed word and dots drawn from `seed`.
pub fn index(site: &Site<'_>, index: &Index, seed: u64) -> String {
    let mut rng = Rng::new(seed);
    let (mut content, style) = hero(&index.hero, &mut rng);
    if let Some(f) = &index.features {
        content.push_str(&features(f));
    }
    if let Some(s) = &index.steps {
        content.push_str(&steps(s));
    }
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
