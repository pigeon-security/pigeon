//! A resumable MIME range walk. Only headers and candidate boundary lines are retained.

use mail_parser::MessageParser;
use serde::{Deserialize, Serialize};

use crate::{Attachment, ContentRef};

const HEADER_BYTES: usize = 16 * 1024;
const BOUNDARY_BYTES: usize = 256;
const MAX_DEPTH: usize = 16;
const MAX_PARTS: usize = 64;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum TransferEncoding {
    Identity,
    Base64,
    QuotedPrintable,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Text,
    Html,
    Attachment,
}

#[derive(Serialize, Deserialize)]
pub struct BodyRange {
    pub start: u64,
    pub end: u64,
    pub encoding: TransferEncoding,
    pub role: Role,
    attachment: Attachment,
}

impl BodyRange {
    pub fn attachment(&self, content: ContentRef) -> Attachment {
        let mut attachment = self.attachment.clone();
        attachment.content = content;
        attachment
    }
}

#[derive(Serialize, Deserialize)]
enum Mode {
    Headers(Vec<u8>),
    Body(BodyRange),
    Ignore,
}

#[derive(Serialize, Deserialize)]
pub struct MimeWalk {
    pub offset: u64,
    pub root_headers: Vec<u8>,
    pub bodies: Vec<BodyRange>,
    pub warnings: Vec<String>,
    root_read: bool,
    mode: Mode,
    boundaries: Vec<String>,
    part: u32,
    line: Vec<u8>,
    line_start: u64,
    prev_newline: u64,
    last_byte: Option<u8>,
}

impl Default for MimeWalk {
    fn default() -> Self {
        Self {
            offset: 0,
            root_headers: Vec::new(),
            bodies: Vec::new(),
            warnings: Vec::new(),
            root_read: false,
            mode: Mode::Headers(Vec::new()),
            boundaries: Vec::new(),
            part: 0,
            line: Vec::new(),
            line_start: 0,
            prev_newline: 0,
            last_byte: None,
        }
    }
}

impl MimeWalk {
    pub fn update(&mut self, chunk: &[u8], eof: bool) {
        for &byte in chunk {
            self.offset += 1;
            if byte == b'\n' {
                let newline = if self.last_byte == Some(b'\r') { 2 } else { 1 };
                self.end_line(newline);
                self.last_byte = None;
            } else {
                let cap = if matches!(self.mode, Mode::Headers(_)) {
                    HEADER_BYTES
                } else {
                    BOUNDARY_BYTES
                };
                if self.line.len() < cap {
                    self.line.push(byte);
                }
                self.last_byte = Some(byte);
            }
        }
        if eof {
            if self.offset > self.line_start {
                self.end_line(0);
            }
            if !self.boundaries.is_empty() {
                self.warn("missing_closing_boundary");
            }
            if matches!(self.mode, Mode::Headers(_)) {
                self.warn("truncated_part");
            }
            self.finish_body(self.offset);
        }
    }

    fn end_line(&mut self, newline: u64) {
        let length = self.offset - self.line_start - u64::from(newline != 0);
        let whole = self.line.len() as u64 == length;
        let mut line = std::mem::take(&mut self.line);
        if newline == 2 && whole {
            line.pop();
        }
        let boundary = whole
            .then(|| boundary_index(&self.boundaries, &line))
            .flatten();
        if let Some((index, closed)) = boundary {
            if matches!(self.mode, Mode::Headers(_)) {
                self.warn("malformed_part");
            }
            self.finish_body(self.line_start.saturating_sub(self.prev_newline));
            if index + 1 < self.boundaries.len() {
                self.warn("missing_closing_boundary");
            }
            self.boundaries.truncate(index + usize::from(!closed));
            if !closed {
                self.part += 1;
                if self.part as usize <= MAX_PARTS {
                    self.mode = Mode::Headers(Vec::new());
                } else {
                    self.warn("resource_limit");
                }
            }
        } else if let Mode::Headers(headers) = &mut self.mode {
            if line.is_empty() && whole {
                let mut headers = std::mem::take(headers);
                headers.extend_from_slice(b"\r\n");
                self.read_headers(headers);
            } else if whole && headers.len() + line.len() + 4 <= HEADER_BYTES {
                headers.extend_from_slice(&line);
                headers.extend_from_slice(b"\r\n");
            } else {
                self.warn("resource_limit");
                self.mode = Mode::Ignore;
            }
        }
        self.line_start = self.offset;
        self.prev_newline = newline;
    }

    fn read_headers(&mut self, headers: Vec<u8>) {
        self.mode = Mode::Ignore;
        let Some(parsed) = MessageParser::default().parse(&headers) else {
            self.warn("malformed_part");
            return;
        };
        let part = parsed.root_part();
        if !self.root_read && self.part == 0 {
            self.root_headers.clone_from(&headers);
            self.root_read = true;
        }
        let content_type = part.content_type();
        if let Some(content_type) = &content_type
            && content_type.ctype().eq_ignore_ascii_case("multipart")
        {
            if self.boundaries.len() == MAX_DEPTH {
                self.warn("resource_limit");
            } else if let Some(boundary) = content_type.attribute("boundary")
                && !boundary.is_empty()
                && boundary.len() <= 70
                && boundary.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            {
                self.boundaries.push(boundary.to_owned());
            } else {
                self.warn("missing_boundary");
            }
            return;
        }
        let media = content_type
            .and_then(|m| Some(format!("{}/{}", m.ctype(), m.subtype()?)))
            .unwrap_or_else(|| "text/plain".into())
            .to_ascii_lowercase();
        let filename = part.attachment_name().map(bounded_text);
        let disposition = part
            .content_disposition()
            .map(|d| d.ctype().to_ascii_lowercase());
        let role = match media.as_str() {
            "text/plain" if filename.is_none() && disposition.as_deref() != Some("attachment") => {
                Role::Text
            }
            "text/html" if filename.is_none() && disposition.as_deref() != Some("attachment") => {
                Role::Html
            }
            _ => Role::Attachment,
        };
        let encoding = match part
            .content_transfer_encoding()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("base64") => TransferEncoding::Base64,
            Some("quoted-printable") => TransferEncoding::QuotedPrintable,
            None | Some("7bit" | "8bit" | "binary") => TransferEncoding::Identity,
            Some(_) => {
                self.warn("unknown_transfer_encoding");
                TransferEncoding::Identity
            }
        };
        self.mode = Mode::Body(BodyRange {
            start: self.offset,
            end: self.offset,
            encoding,
            role,
            attachment: Attachment {
                content: ContentRef {
                    sha256: String::new(),
                    size: 0,
                },
                content_type: bounded_text(&media),
                filename,
                disposition: disposition.as_deref().map(bounded_text),
                content_id: part
                    .content_id()
                    .map(|id| bounded_text(id.trim_matches(['<', '>']))),
                part: self.part,
            },
        });
    }

    fn finish_body(&mut self, end: u64) {
        if let Mode::Body(mut body) = std::mem::replace(&mut self.mode, Mode::Ignore) {
            body.end = end.max(body.start);
            self.bodies.push(body);
        }
    }

    fn warn(&mut self, reason: &str) {
        if !self.warnings.iter().any(|warning| warning == reason) {
            self.warnings.push(reason.to_owned());
        }
    }
}

fn bounded_text(text: &str) -> String {
    let end = text.floor_char_boundary(text.len().min(256));
    text[..end].to_owned()
}

fn boundary_index(boundaries: &[String], line: &[u8]) -> Option<(usize, bool)> {
    let line = line.strip_prefix(b"--")?.trim_ascii_end();
    boundaries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, boundary)| {
            let suffix = line.strip_prefix(boundary.as_bytes())?;
            match suffix {
                b"" => Some((index, false)),
                b"--" => Some((index, true)),
                _ => None,
            }
        })
}

/// Holds only transfer syntax that straddles two range reads.
#[derive(Default, Serialize, Deserialize)]
pub struct Decode {
    pending: Vec<u8>,
    padding_seen: bool,
    pub malformed: bool,
}

impl Decode {
    pub fn update(&mut self, encoding: TransferEncoding, input: &[u8], eof: bool) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        match encoding {
            TransferEncoding::Identity => output.extend_from_slice(input),
            TransferEncoding::Base64 => {
                for &byte in input {
                    if byte.is_ascii_whitespace() {
                        continue;
                    }
                    if self.padding_seen || (byte != b'=' && base64_digit(byte).is_none()) {
                        self.malformed = true;
                    }
                    self.pending.push(byte);
                    if self.pending.len() == 4 {
                        self.base64_group(&mut output);
                    }
                }
                if eof && !self.pending.is_empty() {
                    self.malformed = true;
                    self.base64_group(&mut output);
                }
            }
            TransferEncoding::QuotedPrintable => {
                for &byte in input {
                    self.quoted_byte(byte, &mut output);
                }
                if eof && !self.pending.is_empty() {
                    self.malformed = true;
                    output.append(&mut self.pending);
                }
            }
        }
        output
    }

    fn base64_group(&mut self, output: &mut Vec<u8>) {
        let [a, b, rest @ ..] = self.pending.as_slice() else {
            self.pending.clear();
            self.malformed = true;
            return;
        };
        if let (Some(a), Some(b)) = (base64_digit(*a), base64_digit(*b)) {
            output.push((a << 2) | (b >> 4));
            if let Some(c) = rest.first().copied().and_then(base64_digit) {
                output.push((b << 4) | (c >> 2));
                if let Some(d) = rest.get(1).copied().and_then(base64_digit) {
                    output.push((c << 6) | d);
                }
            } else if rest.get(1).is_some_and(|&last| last != b'=') {
                self.malformed = true;
            }
        } else {
            self.malformed = true;
        }
        self.padding_seen |= self.pending.contains(&b'=');
        self.pending.clear();
    }

    fn quoted_byte(&mut self, byte: u8, output: &mut Vec<u8>) {
        match (self.pending.as_slice(), byte) {
            ([], b'=') => self.pending.push(byte),
            ([], _) => output.push(byte),
            ([b'='], b'\n') | ([b'=', b'\r'], b'\n') => self.pending.clear(),
            ([b'='], b'\r' | b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F') => {
                self.pending.push(byte);
            }
            ([b'=', first], b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F') if *first != b'\r' => {
                output.push(hex(*first) * 16 + hex(byte));
                self.pending.clear();
            }
            _ => {
                self.malformed = true;
                output.append(&mut self.pending);
                if byte == b'=' {
                    self.pending.push(byte);
                } else {
                    output.push(byte);
                }
            }
        }
    }
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn hex(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        _ => byte.to_ascii_lowercase() - b'a' + 10,
    }
}
