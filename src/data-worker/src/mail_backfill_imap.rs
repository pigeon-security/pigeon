//! The historical backfill's read-only, bounded IMAP session over TLS.

use std::future::Future;
use std::time::Duration;

use futures_util::future::{Either, select};
use pigeon_ingest::datastore::MAX_MESSAGE;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use worker::{Delay, SecureTransport, Socket};

const UID_WINDOW: u32 = 1024;
const LINE_LIMIT: usize = 16 * 1024;
const RESPONSE_LINES: usize = 1024;
const RESPONSE_BYTES: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    Gmail,
    Icloud,
    Fastmail,
}

impl Provider {
    pub(crate) fn parse(provider: &str) -> Option<Self> {
        match provider {
            "gmail" => Some(Self::Gmail),
            "icloud" => Some(Self::Icloud),
            "fastmail" => Some(Self::Fastmail),
            _ => None,
        }
    }

    pub(crate) fn host(self) -> &'static str {
        match self {
            Self::Gmail => "imap.gmail.com",
            Self::Icloud => "imap.mail.me.com",
            Self::Fastmail => "imap.fastmail.com",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Transient,
    Throttled,
    Auth,
    Oversize,
    Protocol,
    Disappeared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub uid_validity: u32,
    pub high_uid: u32,
    pub messages: u32,
}

pub(crate) struct Session {
    socket: BufReader<Socket>,
}

impl Session {
    pub(crate) async fn open(
        provider: Provider,
        account: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        let login = format!("LOGIN {} {}", quoted(account)?, quoted(password)?);
        let socket = Socket::builder()
            .secure_transport(SecureTransport::On)
            .connect(provider.host(), 993)
            .map_err(|_| Failure::Transient)?;
        let mut session = Self {
            socket: BufReader::new(socket),
        };
        let authenticated = bounded(async {
            let greeting = session.line().await?;
            let mut words = greeting.split(|&b| b == b' ');
            if words.next() != Some(b"*") {
                return Err(Failure::Protocol);
            }
            let status = words.next().ok_or(Failure::Protocol)?;
            if status.eq_ignore_ascii_case(b"BYE") {
                return Err(rejection(&greeting, Failure::Transient));
            }
            if !status.eq_ignore_ascii_case(b"OK") {
                return Err(Failure::Protocol);
            }
            session.command(&login, Failure::Auth, None).await?;
            Ok(())
        })
        .await;
        if let Err(err) = authenticated {
            session.close().await;
            return Err(err);
        }
        Ok(session)
    }

    pub(crate) async fn snapshot(&mut self) -> Result<Snapshot, Failure> {
        let response = bounded(self.command("EXAMINE INBOX", Failure::Throttled, None)).await?;
        let number = |code: &str| {
            let code = format!("[{code} ");
            response
                .iter()
                .find_map(|frame| response_number(&frame.line, &code))
        };
        let uid_validity = number("UIDVALIDITY")
            .filter(|&value| value > 0)
            .ok_or(Failure::Protocol)?;
        let high_uid = number("UIDNEXT")
            .and_then(|next| next.checked_sub(1))
            .ok_or(Failure::Protocol)?;
        let messages = response
            .iter()
            .rev()
            .find_map(|frame| unsolicited_count(&frame.line, b"EXISTS"))
            .ok_or(Failure::Protocol)?;
        Ok(Snapshot {
            uid_validity,
            high_uid,
            messages,
        })
    }

    pub(crate) async fn search(&mut self, low: u32, high: u32) -> Result<Vec<u32>, Failure> {
        if low == 0 || low > high || high - low >= UID_WINDOW {
            return Err(Failure::Protocol);
        }
        let response = bounded(self.command(
            &format!("UID SEARCH UID {low}:{high}"),
            Failure::Throttled,
            None,
        ))
        .await?;
        let mut found = false;
        let mut uids = Vec::new();
        for frame in response {
            let mut tokens = frame
                .line
                .split(|&byte| byte == b' ')
                .filter(|part| !part.is_empty());
            if tokens.next() != Some(b"*")
                || !tokens
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case(b"SEARCH"))
            {
                continue;
            }
            if found {
                return Err(Failure::Protocol);
            }
            found = true;
            for token in tokens {
                let uid = decimal(token).ok_or(Failure::Protocol)?;
                if !(low..=high).contains(&uid) || uids.len() >= UID_WINDOW as usize {
                    return Err(Failure::Protocol);
                }
                uids.push(uid);
            }
        }
        if !found {
            return Err(Failure::Protocol);
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    pub(crate) async fn fetch(&mut self, uid: u32) -> Result<Vec<u8>, Failure> {
        bounded(async {
            if uid == 0 {
                return Err(Failure::Protocol);
            }
            let sizes = self
                .command(
                    &format!("UID FETCH {uid} (UID RFC822.SIZE)"),
                    Failure::Throttled,
                    None,
                )
                .await?;
            let size = sizes
                .iter()
                .filter(|frame| frame.for_uid(uid))
                .find_map(|frame| attribute(&frame.line, b"RFC822.SIZE"))
                .ok_or(Failure::Disappeared)?;
            if size as u64 > MAX_MESSAGE {
                return Err(Failure::Oversize);
            }
            if size == 0 {
                return Err(Failure::Protocol);
            }
            // Request at most one byte more than expected and refuse any literal beyond the
            // approved size before allocating a receiving buffer.
            let bytes = self
                .command(
                    &format!("UID FETCH {uid} (UID BODY.PEEK[]<0.{}>)", size + 1),
                    Failure::Throttled,
                    Some(size as usize),
                )
                .await?;
            let frame = bytes
                .into_iter()
                .find(|frame| frame.for_uid(uid) && frame.literal.is_some())
                .ok_or(Failure::Disappeared)?;
            frame
                .literal
                .filter(|raw| raw.len() == size as usize)
                .ok_or(Failure::Transient)
        })
        .await
    }

    pub(crate) async fn close(&mut self) {
        let _ = select(
            Box::pin(self.socket.get_mut().close()),
            Box::pin(Delay::from(Duration::from_secs(2))),
        )
        .await;
    }

    async fn command(
        &mut self,
        command: &str,
        fallback: Failure,
        literal_limit: Option<usize>,
    ) -> Result<Vec<Frame>, Failure> {
        // Only one command is outstanding. The tag can be constant on this connection.
        self.socket
            .write_all(format!("A1 {command}\r\n").as_bytes())
            .await
            .map_err(|_| Failure::Transient)?;
        let mut frames = Vec::new();
        let mut received_literal = false;
        let mut response_bytes = 0;
        for _ in 0..RESPONSE_LINES {
            let mut line = self.line().await?;
            response_bytes += line.len();
            if response_bytes > RESPONSE_BYTES {
                return Err(Failure::Protocol);
            }
            if let Some(status) = line.strip_prefix(b"A1 ") {
                let reply = status.split(|&byte| byte == b' ').next();
                return match reply {
                    Some(word) if word.eq_ignore_ascii_case(b"OK") => {
                        frames.push(Frame {
                            line,
                            literal: None,
                        });
                        Ok(frames)
                    }
                    Some(word) if word.eq_ignore_ascii_case(b"NO") => {
                        Err(rejection(status, fallback))
                    }
                    _ => Err(Failure::Protocol),
                };
            }
            if line
                .split(|&byte| byte == b' ')
                .nth(1)
                .is_some_and(|word| word.eq_ignore_ascii_case(b"BYE"))
            {
                return Err(rejection(&line, Failure::Transient));
            }
            if !line.starts_with(b"* ") {
                return Err(Failure::Protocol);
            }
            let length = if is_fetch(&line) {
                literal_len(&line)?
            } else {
                None
            };
            let literal = if let Some(length) = length {
                let limit = literal_limit.ok_or(Failure::Protocol)?;
                let body_prefix = line.split(|&byte| byte == b' ').rev().nth(1);
                if received_literal
                    || length > limit
                    || !body_prefix.is_some_and(|word| {
                        word.strip_prefix(b"(")
                            .unwrap_or(word)
                            .eq_ignore_ascii_case(b"BODY[]<0>")
                    })
                {
                    return Err(Failure::Protocol);
                }
                received_literal = true;
                let mut raw = vec![0; length];
                self.socket
                    .read_exact(&mut raw)
                    .await
                    .map_err(|_| Failure::Transient)?;
                let tail = self.line().await?;
                response_bytes += tail.len();
                if response_bytes > RESPONSE_BYTES {
                    return Err(Failure::Protocol);
                }
                // FETCH can put UID after the body literal. Preserve both attribute sections.
                if tail.last() != Some(&b')') {
                    return Err(Failure::Protocol);
                }
                line.extend_from_slice(&tail);
                Some(raw)
            } else {
                None
            };
            frames.push(Frame { line, literal });
        }
        Err(Failure::Protocol)
    }

    async fn line(&mut self) -> Result<Vec<u8>, Failure> {
        let mut line = Vec::new();
        loop {
            let buffer = self
                .socket
                .fill_buf()
                .await
                .map_err(|_| Failure::Transient)?;
            if buffer.is_empty() {
                return Err(Failure::Transient);
            }
            let newline = buffer.iter().position(|&byte| byte == b'\n');
            let length = newline.map_or(buffer.len(), |index| index + 1);
            if line.len() + length > LINE_LIMIT {
                return Err(Failure::Protocol);
            }
            line.extend_from_slice(&buffer[..length]);
            self.socket.consume(length);
            if newline.is_some() {
                if !line.ends_with(b"\r\n") {
                    return Err(Failure::Protocol);
                }
                line.truncate(line.len() - 2);
                return Ok(line);
            }
        }
    }
}

struct Frame {
    line: Vec<u8>,
    literal: Option<Vec<u8>>,
}

impl Frame {
    fn for_uid(&self, uid: u32) -> bool {
        is_fetch(&self.line) && attribute(&self.line, b"UID") == Some(uid)
    }
}

async fn bounded<T>(future: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
    match select(Box::pin(future), Box::pin(Delay::from(TIMEOUT))).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Err(Failure::Transient),
    }
}

fn quoted(value: &str) -> Result<String, Failure> {
    if value.is_empty() || value.len() > 512 || !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return Err(Failure::Auth);
    }
    let mut result = String::with_capacity(value.len() + 2);
    result.push('"');
    for char in value.chars() {
        if char == '"' || char == '\\' {
            result.push('\\');
        }
        result.push(char);
    }
    result.push('"');
    Ok(result)
}

fn decimal(value: &[u8]) -> Option<u32> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn response_number(line: &[u8], code: &str) -> Option<u32> {
    // Response codes occur immediately after OK. A human-readable notice can mention UIDNEXT.
    let mut words = line.splitn(3, |&byte| byte == b' ');
    if !matches!(words.next(), Some(b"*" | b"A1")) || !words.next()?.eq_ignore_ascii_case(b"OK") {
        return None;
    }
    let line = words.next()?;
    let (prefix, value) = line.split_at_checked(code.len())?;
    if !prefix.eq_ignore_ascii_case(code.as_bytes()) {
        return None;
    }
    let close = value.iter().position(|&byte| byte == b']')?;
    decimal(&value[..close])
}

fn unsolicited_count(line: &[u8], name: &[u8]) -> Option<u32> {
    let mut words = line.split(|&byte| byte == b' ');
    if words.next()? != b"*" {
        return None;
    }
    let count = decimal(words.next()?)?;
    (words.next()?.eq_ignore_ascii_case(name) && words.next().is_none()).then_some(count)
}

fn is_fetch(line: &[u8]) -> bool {
    let mut words = line.splitn(4, |&byte| byte == b' ');
    words.next() == Some(b"*")
        && words.next().and_then(decimal).is_some()
        && words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(b"FETCH"))
        && words.next().is_some_and(|word| word.starts_with(b"("))
}

fn attribute(line: &[u8], name: &[u8]) -> Option<u32> {
    // Numeric FETCH attributes must be at the outermost level. A message's FLAGS
    // list can itself contain keywords named UID or RFC822.SIZE.
    let fields = line
        .splitn(4, |&byte| byte == b' ')
        .nth(3)?
        .strip_prefix(b"(")?;
    let mut depth = 0_u32;
    let mut quoted = false;
    let mut escaped = false;
    let mut after_name = false;
    for field in fields
        .split(|&byte| byte == b' ')
        .filter(|field| !field.is_empty())
    {
        if depth == 0 && !quoted {
            if after_name {
                return decimal(field.strip_suffix(b")").unwrap_or(field));
            }
            if field.eq_ignore_ascii_case(name) {
                after_name = true;
                continue;
            }
        }
        for &byte in field {
            if escaped {
                escaped = false;
            } else if quoted && byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = !quoted;
            } else if !quoted {
                match byte {
                    b'(' => depth += 1,
                    b')' if depth == 0 => return None,
                    b')' => depth -= 1,
                    _ => {}
                }
            }
        }
    }
    None
}

fn literal_len(line: &[u8]) -> Result<Option<usize>, Failure> {
    let Some(prefix) = line.strip_suffix(b"}") else {
        return Ok(None);
    };
    let start = prefix
        .iter()
        .rposition(|&byte| byte == b'{')
        .ok_or(Failure::Protocol)?;
    let length = decimal(&prefix[start + 1..]).ok_or(Failure::Protocol)?;
    Ok(Some(length as usize))
}

fn rejection(status: &[u8], fallback: Failure) -> Failure {
    let status = status.to_ascii_uppercase();
    if [
        b"[LIMIT".as_slice(),
        b"[UNAVAILABLE",
        b"RATE LIMIT",
        b"THROTTL",
        b"TOO MANY",
    ]
    .iter()
    .any(|needle| status.windows(needle.len()).any(|part| part == *needle))
    {
        Failure::Throttled
    } else {
        fallback
    }
}
