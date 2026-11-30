//! The headline's typed word, in CSS alone: each word is a run of one-letter spans whose
//! size follows `--c`, the count of letters typed, and each word has its own keyframes that
//! type it, hold it, delete it, then hand over to the next word, in one shared cycle. A caret
//! follows the last letter. All the words are also stacked, hidden, in one grid cell, so the
//! slot is always as wide as the longest word and nothing after it moves.
//!
//! The order is shuffled once per build from the page's seed, with the last word (when set)
//! always last. With reduced motion the first word stands still and the caret is gone (the
//! stylesheet's part). Screen readers read the first word once.

use super::{Rng, esc};

/// Milliseconds to type one letter.
pub const TYPE_MS: u32 = 85;
/// Milliseconds to delete one letter.
pub const DELETE_MS: u32 = 45;
/// Milliseconds a typed word stays.
pub const HOLD_MS: u32 = 2400;

/// The headline's slot: its HTML and the `<style>` text of its keyframes.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    /// The words in the order they are typed.
    pub order: Vec<String>,
    /// The slot's HTML, a `<span class="slot">`.
    pub html: String,
    /// The keyframes and timings, for a `<style>` in the page's head.
    pub css: String,
}

/// `words` with all but the last shuffled by `rng` when `last` is set (it always comes last),
/// or all of them shuffled when it is not.
pub fn order(words: &[String], last: Option<&str>, rng: &mut Rng) -> Vec<String> {
    let mut head: Vec<String> = words.to_vec();
    for k in (1..head.len()).rev() {
        let j = (rng.next_u64() % (k as u64 + 1)) as usize;
        head.swap(k, j);
    }
    head.extend(last.map(str::to_string));
    head
}

fn pct(ms: u32, total: u32) -> String {
    let p = f64::from(ms) * 100.0 / f64::from(total);
    let s = format!("{p:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s}%")
}

/// The slot for `words` in this order.
pub fn slot(order: &[String]) -> Slot {
    let lens: Vec<u32> = order.iter().map(|w| w.chars().count() as u32).collect();
    let spans: Vec<u32> = lens
        .iter()
        .map(|n| n * TYPE_MS + HOLD_MS + n * DELETE_MS)
        .collect();
    let total: u32 = spans.iter().sum::<u32>().max(1);
    // Start with the first word just typed, as if it had been there all along.
    let delay = lens.first().map_or(0, |n| n * TYPE_MS);
    let mut css = format!(
        ".head .w{{animation-duration:{}ms;animation-delay:-{delay}ms}}\n",
        total
    );
    let mut html = String::from("<span class=\"slot\">");
    if let Some(first) = order.first() {
        html.push_str(&format!("<span class=\"sr\">{}</span>", esc(first)));
    }
    html.push_str("<span class=\"stack\" aria-hidden=\"true\">");
    for w in order {
        html.push_str(&format!("<em class=\"z\">{}</em>", esc(w)));
    }
    let mut start = 0u32;
    for (k, w) in order.iter().enumerate() {
        let n = lens[k];
        let typed = start + n * TYPE_MS;
        let held = typed + HOLD_MS;
        let end = held + n * DELETE_MS;
        // `--on` shows the caret for the word's whole turn; `--c` counts its letters.
        let on = start.saturating_add(1).min(end);
        let off = end.saturating_add(1).min(total);
        css.push_str(&format!(
            "@keyframes t{k}{{0%{{--c:0;--on:0}}{s}{{--c:0;--on:0}}{on}{{--c:0;--on:1}}{t}{{--c:{n};--on:1}}{h}{{--c:{n};--on:1}}{e}{{--c:0;--on:1}}{off}{{--c:0;--on:0}}100%{{--c:0;--on:0}}}}\n.head .w{k}{{animation-name:t{k}}}\n",
            s = pct(start, total),
            on = pct(on, total),
            t = pct(typed, total),
            h = pct(held, total),
            e = pct(end, total),
            off = pct(off, total),
        ));
        html.push_str(&format!("<em class=\"w w{k}\">"));
        for (j, c) in w.chars().enumerate() {
            html.push_str(&format!("<i style=\"--j:{j}\">{}</i>", esc(&c.to_string())));
        }
        html.push_str("</em>");
        start = end;
    }
    html.push_str("</span></span>");
    Slot {
        order: order.to_vec(),
        html,
        css,
    }
}
