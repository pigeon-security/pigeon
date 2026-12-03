//! IMAP mailbox discovery metadata shared by the scheduler and smoke fixtures.

use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::audit::PipelineCounts;

pub const MAX_MAILBOX_BYTES: usize = 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Folder {
    pub raw: String,
    pub mailbox: String,
    pub special_use: Vec<String>,
    pub skip_reason: Option<String>,
}

/// Decode the modified UTF-7 form used by an IMAP session without UTF8=ACCEPT.
pub fn decode_name(raw: &str) -> Option<String> {
    let mut output = String::new();
    let mut rest = raw;
    while let Some((plain, encoded)) = rest.split_once('&') {
        output.push_str(plain);
        let (encoded, after) = encoded.split_once('-')?;
        if encoded.is_empty() {
            output.push('&');
        } else {
            if !encoded
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b','))
            {
                return None;
            }
            let bytes = STANDARD_NO_PAD.decode(encoded.replace(',', "/")).ok()?;
            let (words, trailing) = bytes.as_chunks::<2>();
            if !trailing.is_empty() {
                return None;
            }
            let units = words.iter().copied().map(u16::from_be_bytes);
            for character in char::decode_utf16(units) {
                let character = character.ok()?;
                if character.is_ascii() || character.is_control() {
                    return None;
                }
                output.push(character);
            }
        }
        rest = after;
    }
    output.push_str(rest);
    Some(output)
}

/// Identify a LIST frame before allocating a mailbox literal.
pub fn is_list(line: &[u8]) -> bool {
    line.get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case(b"* LIST "))
}

/// Return the declared mailbox literal size, when LIST used IMAP literal syntax.
pub fn literal_size(line: &[u8]) -> Option<usize> {
    let before = line.strip_suffix(b"}")?;
    let start = before.iter().rposition(|&byte| byte == b'{')?;
    let digits = before.get(start + 1..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// Validate a partial BODY[] origin and declared size before allocating its literal.
pub fn partial_literal_length(line: &[u8], offset: u64, limit: usize) -> Option<usize> {
    let length = literal_size(line)?;
    let body = line.split(|&byte| byte == b' ').rev().nth(1)?;
    let expected = format!("BODY[]<{offset}>");
    let body = body.strip_prefix(b"(").unwrap_or(body);
    (length <= limit && body.eq_ignore_ascii_case(expected.as_bytes())).then_some(length)
}

fn quoted(input: &str) -> Option<(String, &str)> {
    let input = input.strip_prefix('"')?;
    let mut value = String::new();
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            if !matches!(character, '"' | '\\') {
                return None;
            }
            value.push(character);
            escaped = false;
        } else if character == '"' {
            return Some((value, &input[index + 1..]));
        } else if character == '\\' {
            escaped = true;
        } else {
            value.push(character);
        }
    }
    None
}

/// Parse the flags, delimiter and mailbox in one untagged LIST response. A literal
/// is supplied separately from the command line. LIST extension data is optional.
pub fn parse_list(line: &[u8], literal: Option<&[u8]>) -> Option<Folder> {
    if !is_list(line) {
        return None;
    }
    let (flags, rest) = std::str::from_utf8(&line[7..])
        .ok()?
        .strip_prefix('(')?
        .split_once(')')?;
    let rest = rest.strip_prefix(' ')?;
    let mailbox = if rest.starts_with('"') {
        let (delimiter, rest) = quoted(rest)?;
        if delimiter.len() != 1 {
            return None;
        }
        rest.strip_prefix(' ')?
    } else {
        let (nil, rest) = rest.split_once(' ')?;
        if !nil.eq_ignore_ascii_case("NIL") {
            return None;
        }
        rest
    };
    let raw = if let Some(literal) = literal {
        if !mailbox.starts_with('{') || literal_size(line) != Some(literal.len()) {
            return None;
        }
        std::str::from_utf8(literal).ok()?.to_string()
    } else if mailbox.starts_with('"') {
        let (name, tail) = quoted(mailbox)?;
        if !tail.is_empty() && !tail.starts_with(" (") {
            return None;
        }
        name
    } else {
        let (name, tail) = mailbox
            .split_once(' ')
            .map_or((mailbox, ""), |(name, tail)| (name, tail));
        if name.starts_with('{') || (!tail.is_empty() && !tail.starts_with('(')) {
            return None;
        }
        name.to_string()
    };
    let mut special_use = Vec::new();
    let mut skip_reason = None;
    for flag in flags.split_ascii_whitespace() {
        match flag.to_ascii_lowercase().as_str() {
            "\\noselect" if skip_reason.is_none() => skip_reason = Some("noselect".into()),
            "\\nonexistent" => skip_reason = Some("nonexistent".into()),
            "\\sent" => special_use.push("\\Sent".to_owned()),
            "\\archive" => special_use.push("\\Archive".to_owned()),
            "\\drafts" => special_use.push("\\Drafts".to_owned()),
            "\\junk" => special_use.push("\\Junk".to_owned()),
            "\\trash" => special_use.push("\\Trash".to_owned()),
            "\\all" => special_use.push("\\All".to_owned()),
            "\\flagged" => special_use.push("\\Flagged".to_owned()),
            _ => {}
        }
    }
    if (raw.is_empty() && skip_reason.is_none())
        || raw.len() > MAX_MAILBOX_BYTES
        || !raw.bytes().all(|b| (b' '..=b'~').contains(&b))
    {
        return None;
    }
    let mailbox = decode_name(&raw)?;
    if mailbox.len() > MAX_MAILBOX_BYTES {
        return None;
    }
    special_use.sort();
    special_use.dedup();
    Some(Folder {
        raw: if raw.eq_ignore_ascii_case("INBOX") {
            "INBOX".into()
        } else {
            raw
        },
        mailbox,
        special_use,
        skip_reason,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub uid_validity: u32,
    pub high_uid: u32,
    pub messages: u32,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct FolderCursor {
    pub mailbox: String,
    pub special_use: Vec<String>,
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_skip_reason: Option<String>,
    pub uid_validity: Option<u32>,
    pub high_uid: u32,
    pub last_uid: u32,
    pub expected: Option<u64>,
    pub epoch_examined: u64,
    pub done: bool,
    pub counts: PipelineCounts,
}

impl FolderCursor {
    pub fn new(mailbox: String) -> Self {
        Self {
            mailbox,
            special_use: Vec::new(),
            skip_reason: None,
            manifest_skip_reason: None,
            uid_validity: None,
            high_uid: 0,
            last_uid: 0,
            expected: None,
            epoch_examined: 0,
            done: false,
            counts: PipelineCounts::default(),
        }
    }

    pub fn observe(&mut self, snapshot: Snapshot) -> bool {
        if self.uid_validity == Some(snapshot.uid_validity) {
            return false;
        }
        self.uid_validity = Some(snapshot.uid_validity);
        self.high_uid = snapshot.high_uid;
        self.last_uid = 0;
        self.expected = Some(snapshot.messages.into());
        self.epoch_examined = 0;
        self.done = false;
        true
    }

    pub fn record_delta(&mut self, before: &PipelineCounts, after: &PipelineCounts) {
        let examined = after.examined - before.examined;
        self.epoch_examined += examined;
        self.counts.examined += examined;
        self.counts.stored += after.stored - before.stored;
        self.counts.duplicates += after.duplicates - before.duplicates;
        self.counts.failed += after.failed - before.failed;
        self.counts.bytes_read += after.bytes_read - before.bytes_read;
        self.counts.bytes_written += after.bytes_written - before.bytes_written;
        self.counts.parse_failed += after.parse_failed - before.parse_failed;
        for (&reason, &current) in &after.parse_failures {
            let previous = before
                .parse_failures
                .get(&reason)
                .copied()
                .unwrap_or_default();
            if current > previous {
                *self.counts.parse_failures.entry(reason).or_default() += current - previous;
            }
        }
    }
}

/// Refresh the server listing while preserving the state of discovered folders.
pub fn refresh_folders(cursors: &mut BTreeMap<String, FolderCursor>, folders: Vec<Folder>) -> bool {
    let mut found = std::collections::BTreeSet::new();
    for folder in folders {
        if !found.insert(folder.raw.clone()) {
            continue;
        }
        let cursor = cursors
            .entry(folder.raw)
            .or_insert_with(|| FolderCursor::new(folder.mailbox.clone()));
        cursor.mailbox = folder.mailbox;
        cursor.special_use = folder.special_use;
        if cursor.skip_reason.is_some() && folder.skip_reason.is_none() {
            // A folder that returned must be examined again, even if its prior epoch
            // had reached its high-water mark.
            cursor.done = false;
        }
        cursor.skip_reason = folder.skip_reason;
        if cursor.skip_reason.is_some() {
            cursor.done = true;
        }
    }
    for (raw, cursor) in &mut *cursors {
        if !found.contains(raw) {
            cursor.done = true;
            cursor.skip_reason = Some("disappeared".into());
        }
    }
    cursors.values().all(|folder| folder.done)
}
