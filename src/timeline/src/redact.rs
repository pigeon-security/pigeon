//! Whether a redacted text leaks into a rendered page. A page leaks a text when a reader or a
//! machine could read it there: in the page's text (tags stripped, entities decoded, so
//! `Bo <b>Q</b>` reads `Bo Q`), in an attribute that carries content (`title`, `alt`,
//! `aria-label`, `content`, `href`, `src`, `data-typed`), or JSON-escaped (in JSON-LD or a
//! manifest). A match is a whole word or words: `Al` does not match `Always`.
//!
//! The limits: text split by markup inside a word (`Q<b>uillon</b>`) is caught by the text
//! check, but text spelled differently (other case, other entities than HTML's and JSON's,
//! Unicode look-alikes, an image of it) is not.

/// Attributes whose values are the page's own markup, never content.
const MARKUP_ATTRS: [&str; 36] = [
    "class",
    "style",
    "id",
    "type",
    "rel",
    "target",
    "role",
    "width",
    "height",
    "lang",
    "dir",
    "charset",
    "name",
    "property",
    "media",
    "sizes",
    "http-equiv",
    "datetime",
    "crossorigin",
    "integrity",
    "loading",
    "aria-hidden",
    "aria-pressed",
    "aria-labelledby",
    "data-track",
    "data-tracks",
    "data-ev",
    "data-side",
    "data-col",
    "data-cols",
    "data-colour",
    "data-partner",
    "data-r",
    "data-a",
    "data-b",
    "data-hand",
];

/// Words the timeline's own markup prints. A redaction that names one of them collides with
/// the page itself.
pub const OWN_WORDS: [&str; 30] = [
    "Always shown",
    "redacted",
    "Timeline",
    "Tracks",
    "now",
    "until",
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
    "Jan",
    "Feb",
    "Mar",
    "Apr",
    "Jun",
    "Jul",
    "Aug",
    "Sep",
    "Oct",
    "Nov",
    "Dec",
    "Show on the timeline",
];

/// `s` as it reads inside a JSON string (`"` as `\"`, `<` as `<`).
pub fn json_escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Decodes HTML and XML entities: the named ones pages use, and every numeric one.
pub fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[..rest.len().min(12)].find(';');
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Runs of whitespace as one space.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `needle` occurs in `hay` as whole words: not inside a longer word on either side.
pub fn has_words(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    let first = needle.chars().next().is_some_and(char::is_alphanumeric);
    let last = needle
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric);
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle) {
        let at = from + i;
        let end = at + needle.len();
        if (!first || edge(hay[..at].chars().next_back()))
            && (!last || edge(hay[end..].chars().next()))
        {
            return true;
        }
        from = at + hay[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// What a page says: its text twice (tags dropped, and tags as spaces), and each content
/// attribute's value, all decoded.
fn readable(page: &str) -> Vec<String> {
    let (mut joined, mut spaced, mut attrs) = (String::new(), String::new(), Vec::new());
    let mut rest = page;
    while let Some(i) = rest.find('<') {
        joined.push_str(&rest[..i]);
        spaced.push_str(&rest[..i]);
        spaced.push(' ');
        rest = &rest[i..];
        let Some(end) = tag_end(rest) else {
            break;
        };
        let tag = &rest[1..end];
        attrs.extend(content_attrs(tag));
        rest = &rest[end + 1..];
    }
    joined.push_str(rest);
    spaced.push_str(rest);
    let mut out = vec![squash(&decode(&joined)), squash(&decode(&spaced))];
    out.extend(attrs.iter().map(|a| squash(&decode(a))));
    out
}

/// The end (`>`) of the tag that starts `s`, outside quoted values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// The values of a tag's attributes that carry content.
fn content_attrs(tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = tag;
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq]
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let after = &rest[eq + 1..];
        let (value, next) = match after.chars().next() {
            Some(q @ ('"' | '\'')) => match after[1..].find(q) {
                Some(e) => (&after[1..1 + e], &after[e + 2..]),
                None => (&after[1..], ""),
            },
            _ => {
                let e = after.find(char::is_whitespace).unwrap_or(after.len());
                (&after[..e], &after[e..])
            }
        };
        if !MARKUP_ATTRS.contains(&name.as_str()) {
            out.push(value.to_string());
        }
        rest = next;
    }
    out
}

/// Whether the redacted text `r` can be read in `page` (HTML, XML or JSON).
pub fn leaks(page: &str, r: &str) -> bool {
    let r = squash(r);
    if r.is_empty() {
        return false;
    }
    let json = json_escaped(&r);
    if json != r && has_words(page, &json) {
        return true;
    }
    readable(page)
        .iter()
        .any(|text| has_words(text, &r) || has_words(text, &json))
}

/// Whether `r` names words the page prints itself (`own` and [`OWN_WORDS`]), so it can never
/// be hidden there: the problem then says so.
pub fn names_own_words(r: &str, own: &[&str]) -> bool {
    OWN_WORDS.iter().chain(own).any(|w| has_words(w, r.trim()))
}
