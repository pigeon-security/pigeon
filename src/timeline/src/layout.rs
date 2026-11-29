//! Where everything goes: the rows of the spine, newest first, and the rows each item covers.
//!
//! Every year from the earliest date to the latest is a row, its year marker; below it, a row
//! for each month of that year in which something starts or an event falls (newest first), and,
//! when an event is dated by its year alone, one unlabelled row under the marker for it. A
//! month that only `hide_month` items mark has no label. Nothing else makes a row.
//!
//! Rows are ordered by a position: a month row at `4 × month`, a year's unlabelled row and its
//! marker just above its December (`4 × (December) + 1` and `+ 2`). An item from `from` to
//! `to` covers the rows from `4 × from` up to, not including, `4 × to`: contiguous, and a
//! year-only `from` covers that whole year.

use std::collections::{BTreeMap, BTreeSet};

use super::model::{Date, Items, Timeline};

/// What marks a row on the spine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    /// The year's marker, at the top of its months.
    Year(u16),
    /// A month (`Some`), or the year's unlabelled row for year-dated events (`None`); `label`
    /// when anything in it shows its month.
    Month { month: Option<u8>, label: bool },
}

/// One row.
#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub marker: Marker,
    pub pos: i64,
    /// The tracks (by index) with something in the row: an event, or something that starts.
    pub tracks: Vec<usize>,
}

/// The rows an item covers: `top` (newest) to `bottom` (oldest, where it starts), and `hand`,
/// the row of the month it hands over to (its `to`) when that month has a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub top: usize,
    pub bottom: usize,
    pub hand: Option<usize>,
}

/// The rows of a timeline.
pub(crate) struct Layout {
    pub rows: Vec<Row>,
}

const fn month_pos(month_index: i64) -> i64 {
    month_index * 4
}

const fn yearly_pos(year: i64) -> i64 {
    (year * 12 + 11) * 4 + 1
}

const fn year_pos(year: i64) -> i64 {
    (year * 12 + 11) * 4 + 2
}

impl Layout {
    pub fn new(t: &Timeline) -> Layout {
        // month index -> (any label shown, tracks); year -> tracks with year-dated events.
        let mut months: BTreeMap<i64, (bool, BTreeSet<usize>)> = BTreeMap::new();
        let mut yearly: BTreeMap<u16, BTreeSet<usize>> = BTreeMap::new();
        let mut years: BTreeSet<u16> = BTreeSet::new();
        let mut start = |ti: usize, d: Option<Date>, hide: bool, years: &mut BTreeSet<u16>| {
            if let Some(d) = d {
                years.insert(d.year);
                if d.month.is_some() {
                    let m = months.entry(d.month_index()).or_default();
                    m.0 |= !hide;
                    m.1.insert(ti);
                }
            }
        };
        for (ti, track) in t.tracks.iter().enumerate() {
            match &track.items {
                Items::Events(es) => {
                    for e in es {
                        if e.date.month.is_some() {
                            start(ti, Some(e.date), e.hide_month, &mut years);
                        } else {
                            years.insert(e.date.year);
                            yearly.entry(e.date.year).or_default().insert(ti);
                        }
                    }
                }
                Items::Spans { spans, .. } => {
                    for s in spans {
                        start(ti, s.from, s.hide_month, &mut years);
                        if let Some(to) = s.to {
                            years.insert(to.year);
                        }
                    }
                }
                Items::Groups(gs) => {
                    for g in gs {
                        start(ti, g.span.from, g.span.hide_month, &mut years);
                        if let Some(to) = g.span.to {
                            years.insert(to.year);
                        }
                        for c in &g.children {
                            start(ti, c.from, c.hide_month || g.span.hide_month, &mut years);
                            if let Some(to) = c.to {
                                years.insert(to.year);
                            }
                        }
                    }
                }
            }
        }
        let mut rows = Vec::new();
        let (Some(&first), Some(&last)) = (years.first(), years.last()) else {
            return Layout { rows };
        };
        for y in (first..=last).rev() {
            rows.push(Row {
                marker: Marker::Year(y),
                pos: year_pos(i64::from(y)),
                tracks: Vec::new(),
            });
            if let Some(ts) = yearly.get(&y) {
                rows.push(Row {
                    marker: Marker::Month {
                        month: None,
                        label: false,
                    },
                    pos: yearly_pos(i64::from(y)),
                    tracks: ts.iter().copied().collect(),
                });
            }
            let lo = i64::from(y) * 12;
            for (&mi, (label, ts)) in months.range(lo..lo + 12).rev() {
                rows.push(Row {
                    marker: Marker::Month {
                        month: Some((mi - lo + 1) as u8),
                        label: *label,
                    },
                    pos: month_pos(mi),
                    tracks: ts.iter().copied().collect(),
                });
            }
        }
        Layout { rows }
    }

    /// The rows an item from `from` to `to` covers.
    pub fn place(&self, from: Option<Date>, to: Option<Date>) -> Place {
        let s = from.map_or(i64::MIN, |d| month_pos(d.month_index()));
        let e = to.map_or(i64::MAX, |d| month_pos(d.month_index()));
        let top = self.rows.iter().position(|r| r.pos < e);
        let bottom = self.rows.iter().rposition(|r| r.pos >= s);
        let hand = to.and_then(|d| {
            let p = month_pos(d.month_index());
            self.rows.iter().position(|r| {
                r.pos == p && matches!(r.marker, Marker::Month { month: Some(_), .. })
            })
        });
        let last = self.rows.len().saturating_sub(1);
        match (top, bottom) {
            (Some(t), Some(b)) if t <= b => Place {
                top: t,
                bottom: b,
                hand,
            },
            // Covers no row (it begins and ends between two): the row it starts in, else the
            // nearest one.
            (t, b) => {
                let at = from
                    .and_then(|d| {
                        self.rows
                            .iter()
                            .position(|r| r.pos == month_pos(d.month_index()))
                    })
                    .or(b)
                    .or(t)
                    .unwrap_or(0)
                    .min(last);
                Place {
                    top: at,
                    bottom: at,
                    hand: None,
                }
            }
        }
    }

    /// The row an event is listed in.
    pub fn event_row(&self, d: Date) -> usize {
        let want = if d.month.is_some() {
            month_pos(d.month_index())
        } else {
            yearly_pos(i64::from(d.year))
        };
        self.rows.iter().position(|r| r.pos == want).unwrap_or(0)
    }
}

/// Each track's side column (by index, left to right): groups tracks and spans tracks drawn on
/// their own take one each, in track order; a spans track drawn `inside` a groups track shares
/// its column; events tracks have none.
pub(crate) fn columns(t: &Timeline) -> Vec<Option<usize>> {
    let mut out: Vec<Option<usize>> = vec![None; t.tracks.len()];
    let mut next = 0;
    for (i, track) in t.tracks.iter().enumerate() {
        match &track.items {
            Items::Groups(_) | Items::Spans { inside: None, .. } => {
                out[i] = Some(next);
                next += 1;
            }
            _ => {}
        }
    }
    for (i, track) in t.tracks.iter().enumerate() {
        if let Items::Spans {
            inside: Some(parent),
            ..
        } = &track.items
        {
            out[i] = t
                .tracks
                .iter()
                .position(|p| &p.id == parent && matches!(p.items, Items::Groups(_)))
                .and_then(|p| out[p]);
            if out[i].is_none() {
                out[i] = Some(next);
                next += 1;
            }
        }
    }
    out
}
