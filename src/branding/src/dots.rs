//! The hero's moving dots, as SVG with no script. Two kinds of walk take turns on the hero's dot
//! grid, computed here from the page's seed:
//!
//! - **calm** (the accent, three strands): enters at the right and steps left at a steady pace,
//!   only ever straight on or a little down; turns down at a right angle and comes back to the
//!   right on a lower, steadier path, and leaves;
//! - **doubt** (dull, one strand that starts as three): enters at the left and moves right,
//!   hesitating, drifting a row, and sometimes going back over itself; most give up part way
//!   and go back the way they came.
//!
//! Each walk is a path through grid points. A dot pattern fills a rectangle masked by that path
//! stroked in short and long dashes: the dash windows end at the walk's head and slide along the
//! path by SMIL `<animate>` on `stroke-dashoffset`, so the dots light up as the head arrives and
//! fade, in steps, behind it. The head is two circles moved along the path by
//! `<animateMotion>`. Pauses are keyframes where the windows stand still. All walks share one
//! cycle and one clock (the document's), so they never overlap. The stylesheet anchors the SVG
//! to the bottom of the hero and centres it, the same as the background's dots, so every lit
//! dot sits on a grid dot, and hides it when motion is reduced.
//!
//! `fly@1` ([`Family::Fly`]) draws the same doubtful walks from the same seed, and no calm
//! ones: they run back to back, each starting [`FLY_GAP_MS`] after the one before it leaves,
//! the first [`FLY_FIRST_MS`] after load; its stylesheet fills them with the accent.

use super::{Family, Rng};

/// The grid's pitch, in pixels.
pub const STEP: i32 = 16;
/// Columns across the drawing; the page's centre is column `COLS / 2`.
pub const COLS: i32 = 120;
/// Rows down the drawing, which sits on the hero's bottom edge.
pub const ROWS: i32 = 20;
/// The drawing's size.
pub const WIDTH: i32 = COLS * STEP;
/// The drawing's size.
pub const HEIGHT: i32 = ROWS * STEP;

/// The highest row a walk uses: below the hero's text on wide screens.
const TOP: i32 = 9;
/// The lowest row a walk uses (the last three fade into the section below).
const BOTTOM: i32 = 16;

/// The pause before the first walk, and between one walk's head leaving and the next starting.
const GAP_MS: f64 = 1600.0;
const FIRST_MS: f64 = 900.0;

/// `fly`: the pause before the first walk, and between one walk's head leaving and the next.
const FLY_GAP_MS: f64 = 1000.0;
const FLY_FIRST_MS: f64 = 1000.0;

/// One unit of a walk: a step to a neighbouring grid point, or a tick standing still.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Step(i32, i32),
    Pause,
}

/// A walk: where it starts and its moves, one per tick.
#[derive(Clone, Debug)]
struct Walk {
    start: (i32, i32),
    moves: Vec<Move>,
}

/// How a kind of walk is drawn.
struct Style {
    /// Milliseconds per tick.
    tick: f64,
    /// The dash windows' lengths in cells, shortest first: the tail's fade.
    tails: &'static [i32],
    /// The mask's stroke width: three rows for three strands, one for one.
    width: i32,
    /// The class of its pattern's dots and head.
    class: &'static str,
}

const CALM: Style = Style {
    tick: 1000.0 / 34.0,
    tails: &[8, 30, 70, 140],
    width: 48,
    class: "calm",
};

const DOUBT: Style = Style {
    tick: 1000.0 / 28.0,
    tails: &[6, 22, 50, 84],
    width: 16,
    class: "doubt",
};

/// The calm walk.
fn calm(rng: &mut Rng) -> Walk {
    let hi = BOTTOM - 1;
    let (mut c, mut r) = (COLS + 1, rng.range(TOP, TOP + 2));
    let start = (c, r);
    let turn_at = rng.range(24, 40);
    let mut moves = Vec::new();
    // Out: to the left, sometimes a jog of one to three rows down, leaving room to turn.
    while c > turn_at {
        c -= 1;
        moves.push(Move::Step(-1, 0));
        if rng.chance(0.2) {
            let to = (r + rng.range(1, 3)).min(hi - 3).max(r);
            for _ in r..to {
                moves.push(Move::Step(0, 1));
            }
            r = to;
        }
    }
    // The turn: a right angle, three to six rows down.
    let down = rng.range(3, 6).min(hi - r).max(1);
    for _ in 0..down {
        moves.push(Move::Step(0, 1));
    }
    r += down;
    // Home: to the right, rarely a row down, until it leaves.
    while c <= COLS + 1 {
        c += 1;
        moves.push(Move::Step(1, 0));
        if r < hi && rng.chance(0.08) {
            moves.push(Move::Step(0, 1));
            r += 1;
        }
    }
    Walk { start, moves }
}

/// The doubtful walk; `gives_up` when it turns back part way.
fn doubt(rng: &mut Rng, gives_up: bool) -> Walk {
    let line = (TOP + BOTTOM) / 2;
    let (mut c, mut r) = (-1, rng.range(line - 2, line + 2));
    let start = (c, r);
    let fail_at = if gives_up {
        rng.range(COLS * 12 / 100 + 10, COLS * 90 / 100 - 10)
    } else {
        i32::MAX
    };
    let (mut pause, mut back, mut reversals, mut gave_up) = (0, 0, 0, false);
    let mut moves = Vec::new();
    let toward_line = |r: i32, rng: &mut Rng| {
        if r < line - 3 {
            1
        } else if r > line + 3 || rng.chance(0.5) {
            -1
        } else {
            1
        }
    };
    for _ in 0..900 {
        let x = rng.unit();
        let (mut dx, mut dy) = (0, 0);
        if !gave_up && c >= fail_at {
            gave_up = true;
            back = 0;
        }
        if gave_up {
            if pause > 0 {
                pause -= 1;
            } else if x < 0.12 {
                pause = rng.range(1, 2);
            } else if x < 0.24 {
                dy = toward_line(r, rng);
            } else {
                dx = -1;
            }
        } else if back > 0 {
            dx = -1;
            back -= 1;
        } else if pause > 0 {
            pause -= 1;
        } else if x < 0.07 && reversals < 3 && c > 10 && c < COLS - 6 {
            reversals += 1;
            back = rng.range(3, 8);
            dy = toward_line(r, rng);
        } else if x < 0.2 {
            pause = rng.range(1, 3);
        } else if x < 0.4 {
            dy = toward_line(r, rng);
        } else {
            dx = 1;
        }
        let ny = (r + dy).clamp(TOP, BOTTOM);
        dy = ny - r;
        c += dx;
        r = ny;
        moves.push(if dx == 0 && dy == 0 {
            Move::Pause
        } else {
            Move::Step(dx, dy)
        });
        if c > COLS + 1 || (gave_up && c < -1) {
            break;
        }
    }
    Walk { start, moves }
}

/// A grid point's position in the drawing.
fn at((c, r): (i32, i32)) -> (i32, i32) {
    (c * STEP, STEP / 2 + r * STEP)
}

/// The path through the first `upto` moves' points, straight runs joined, as SVG path data.
fn path(w: &Walk, upto: usize) -> String {
    let mut points = vec![w.start];
    let mut dir: Option<(i32, i32)> = None;
    let mut p = w.start;
    for m in w.moves.iter().take(upto) {
        let Move::Step(dx, dy) = *m else { continue };
        p = (p.0 + dx, p.1 + dy);
        if dir == Some((dx, dy)) {
            *points.last_mut().unwrap() = p;
        } else {
            points.push(p);
            dir = Some((dx, dy));
        }
    }
    let mut d = String::new();
    for (i, q) in points.iter().enumerate() {
        let (x, y) = at(*q);
        d.push_str(&format!("{}{x} {y}", if i == 0 { "M" } else { "L" }));
    }
    d
}

/// Cells moved by the first `upto` moves.
fn length(w: &Walk, upto: usize) -> i32 {
    w.moves
        .iter()
        .take(upto)
        .filter(|m| matches!(m, Move::Step(..)))
        .count() as i32
}

/// The walk's (milliseconds since it started, cells moved) at each change of pace: its start,
/// each pause's start and end, and its end.
fn pace(w: &Walk, tick: f64) -> Vec<(f64, f64)> {
    let mut out = vec![(0.0, 0.0)];
    let (mut t, mut d) = (0.0, 0.0);
    let mut moving = true;
    for m in &w.moves {
        let now_moving = matches!(m, Move::Step(..));
        if now_moving != moving {
            out.push((t, d));
            moving = now_moving;
        }
        t += tick;
        if now_moving {
            d += 1.0;
        }
    }
    out.push((t, d));
    out
}

fn num(v: f64, places: usize) -> String {
    let s = format!("{v:.places$}");
    if s.contains('.') {
        let s = s.trim_end_matches('0').trim_end_matches('.');
        if s == "-0" { "0".into() } else { s.to_string() }
    } else {
        s
    }
}

/// One walk placed in the cycle: when it starts, its keyframes (ms in the cycle, px moved),
/// and when its head leaves.
struct Placed {
    walk: Walk,
    style: &'static Style,
    keys: Vec<(f64, f64)>,
    start: f64,
    end: f64,
}

/// The `keyTimes` and the values of `f` at each key.
fn track(keys: &[(f64, f64)], total: f64, f: impl Fn(f64) -> String) -> (String, String) {
    let mut times = Vec::new();
    let mut values = Vec::new();
    for (i, (t, s)) in keys.iter().enumerate() {
        let k = if i == 0 {
            "0".to_string()
        } else if i == keys.len() - 1 {
            "1".to_string()
        } else {
            num((t / total).clamp(0.0, 1.0), 5)
        };
        times.push(k);
        values.push(f(*s));
    }
    (times.join(";"), values.join(";"))
}

/// The hero's SVG for the page seeded by `rng`, moving as `family` does.
pub fn svg(rng: &mut Rng, family: Family) -> String {
    let fly = family == Family::Fly;
    let (first, gap) = if fly {
        (FLY_FIRST_MS, FLY_GAP_MS)
    } else {
        (FIRST_MS, GAP_MS)
    };
    // Calm and doubt take turns, three each; most doubtful walks give up. `fly` draws the calm
    // walks from the seed too, so its doubtful walks are the same, and then leaves them out.
    let mut walks: Vec<(Walk, &'static Style)> = Vec::new();
    for _ in 0..3 {
        let c = calm(rng);
        if !fly {
            walks.push((c, &CALM));
        }
        let gives_up = rng.chance(0.7);
        walks.push((doubt(rng, gives_up), &DOUBT));
    }
    let mut placed = Vec::new();
    let mut t = first;
    let mut total: f64 = 0.0;
    for (walk, style) in walks {
        let p = (length(&walk, walk.moves.len()) * STEP) as f64;
        let longest = (*style.tails.last().unwrap_or(&0) * STEP) as f64;
        let pre = -(STEP as f64) * 0.75;
        let mut keys = vec![(0.0, pre), (t, pre)];
        let mut end = t;
        for (dt, d) in pace(&walk, style.tick) {
            keys.push((t + dt, d * STEP as f64));
            end = t + dt;
        }
        // The tail drains off the end at the same pace.
        let drain = end + longest / STEP as f64 * style.tick;
        keys.push((drain, p + longest));
        total = total.max(drain);
        placed.push(Placed {
            walk,
            style,
            keys,
            start: t,
            end,
        });
        t = end + gap;
    }
    // `fly` restarts once the last tail has drained, then waits only its first pause; the
    // branding page also keeps the pause after its last walk.
    let total = if fly { total } else { total.max(t) }.ceil();
    for p in &mut placed {
        let last = p.keys.last().map_or(0.0, |k| k.1);
        p.keys.push((total, last));
    }
    let dur = format!("{}ms", total as i64);
    let mut out = format!(
        "<svg class=\"pin\" aria-hidden=\"true\" focusable=\"false\" width=\"{WIDTH}\" height=\"{HEIGHT}\" viewBox=\"0 0 {WIDTH} {HEIGHT}\"><defs>"
    );
    for (id, class) in [("bd-pa", "calm"), ("bd-pd", "doubt"), ("bd-ps", "side")] {
        if fly && class == "calm" {
            continue;
        }
        out.push_str(&format!(
            "<pattern id=\"{id}\" width=\"{STEP}\" height=\"{STEP}\" patternUnits=\"userSpaceOnUse\" x=\"-{h}\" y=\"0\"><circle class=\"{class}\" cx=\"{h}\" cy=\"{h}\" r=\"2\"/></pattern>",
            h = STEP / 2
        ));
    }
    out.push_str("</defs>");
    for (i, p) in placed.iter().enumerate() {
        let all = p.walk.moves.len();
        let d = path(&p.walk, all);
        let plen = (length(&p.walk, all) * STEP) as f64;
        // Layers: the dash windows ending at the head, `(path, stroke width, tail cells)`.
        let layers: Vec<(String, i32, i32)> = p
            .style
            .tails
            .iter()
            .map(|cells| (d.clone(), p.style.width, *cells))
            .collect();
        let mut side = None;
        if p.style.class == "doubt" {
            // The doubtful walk starts as three strands and thins to one: side strands along
            // the first moves only, until 45% of its way.
            let mut upto = 0;
            let mut cells = 0;
            for (k, m) in p.walk.moves.iter().enumerate() {
                if matches!(m, Move::Step(..)) {
                    cells += 1;
                }
                if f64::from(cells) > f64::from(length(&p.walk, all)) * 0.45 {
                    upto = k;
                    break;
                }
            }
            side = Some((path(&p.walk, upto), 48, 30));
        }
        out.push_str(&format!(
            "<g class=\"walk {}\"><mask id=\"bd-m{i}\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"{WIDTH}\" height=\"{HEIGHT}\">",
            p.style.class
        ));
        let dash = |out: &mut String, d: &str, width: i32, cells: i32| {
            let l = f64::from(cells * STEP);
            let (times, values) = track(&p.keys, total, |s| num(l - (s + 8.0), 1));
            out.push_str(&format!(
                "<path d=\"{d}\" fill=\"none\" stroke=\"#fff\" stroke-opacity=\".3\" stroke-width=\"{width}\" stroke-dasharray=\"{l} 100000\" stroke-dashoffset=\"{o}\"><animate attributeName=\"stroke-dashoffset\" dur=\"{dur}\" repeatCount=\"indefinite\" keyTimes=\"{times}\" values=\"{values}\"/></path>",
                l = num(l, 0),
                o = num(l + 4.0, 1),
            ));
        };
        for (d, width, cells) in &layers {
            dash(&mut out, d, *width, *cells);
        }
        out.push_str("</mask>");
        let pattern = if p.style.class == "calm" {
            "bd-pa"
        } else {
            "bd-pd"
        };
        if let Some((sd, width, cells)) = side.take() {
            out.push_str(&format!(
                "<mask id=\"bd-s{i}\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"{WIDTH}\" height=\"{HEIGHT}\">"
            ));
            dash(&mut out, &sd, width, cells);
            dash(&mut out, &sd, width, cells / 3);
            out.push_str(&format!(
                "</mask><rect width=\"{WIDTH}\" height=\"{HEIGHT}\" fill=\"url(#bd-ps)\" mask=\"url(#bd-s{i})\"/>"
            ));
        }
        out.push_str(&format!(
            "<rect width=\"{WIDTH}\" height=\"{HEIGHT}\" fill=\"url(#{pattern})\" mask=\"url(#bd-m{i})\"/>"
        ));
        // The head: hidden before the walk starts and after it ends.
        let (times, points) = track(&p.keys, total, |s| num((s / plen).clamp(0.0, 1.0), 5));
        let (st, en) = (p.start / total, p.end / total);
        out.push_str(&format!(
            "<g class=\"head {c}\" opacity=\"0\"><circle class=\"glow\" r=\"{g}\"/><circle r=\"{r}\"/><animateMotion dur=\"{dur}\" repeatCount=\"indefinite\" calcMode=\"linear\" keyTimes=\"{times}\" keyPoints=\"{points}\" path=\"{d}\"/><animate attributeName=\"opacity\" dur=\"{dur}\" repeatCount=\"indefinite\" keyTimes=\"0;{a};{a};{b};{b};1\" values=\"0;0;1;1;0;0\"/></g></g>",
            c = p.style.class,
            g = if p.style.class == "calm" { "7.7" } else { "7" },
            r = if p.style.class == "calm" { "3.2" } else { "3" },
            a = num(st, 5),
            b = num(en, 5),
        ));
    }
    out.push_str("</svg>");
    out
}
