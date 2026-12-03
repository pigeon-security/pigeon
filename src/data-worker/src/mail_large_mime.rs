//! Bounded MIME extraction from pinned ranges of one retained historical message.

use pigeon_email::{
    Attachment, ContentRef, Error as ParseError, Source,
    stream::{BodyRange, Decode, MimeWalk, Role},
};
use pigeon_ingest::{
    backup_digest::BackupDigest, datastore::sha256_hex, immutable_multipart::MAX_BYTES,
    mail_digest::MailBlake3,
};
use serde::{Deserialize, Serialize};
use worker::{Env, Error, Result};

use crate::{
    mail::{ImportedAttachment, ParsedMail, Published},
    mail_large::{CHUNK_BYTES, STAGING_PREFIX, Staged},
};

const BUFFERED: u64 = 8 * 1024 * 1024;
const TEXT_BYTES: u64 = 16 * 1024;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Extraction {
    walk: MimeWalk,
    body_index: usize,
    body: Option<PartWork>,
    text: Option<String>,
    html: Option<ContentRef>,
    attachments: Vec<(Attachment, String, bool)>,
    extra_written: u64,
    invalid_encoding: bool,
    text_truncated: bool,
}

impl Extraction {
    pub(super) async fn step(
        &mut self,
        env: &Env,
        id: &str,
        content: ContentRef,
        source: Source,
        dry_run: bool,
        mut read: impl AsyncFnMut(u64, u64) -> Result<Vec<u8>>,
    ) -> Result<Option<ParsedMail>> {
        let buffered_limit = if dry_run { CHUNK_BYTES } else { BUFFERED };
        if content.size <= buffered_limit {
            let raw = checked_read(&mut read, 0, content.size).await?;
            if sha256_hex(&raw) != content.sha256 {
                return Err(fail("historical mail range digest changed"));
            }
            return Ok(Some(ParsedMail::buffered(pigeon_email::parse(
                &raw, source,
            ))));
        }
        if self.walk.offset < content.size {
            let offset = self.walk.offset;
            let length = (content.size - offset).min(CHUNK_BYTES);
            let bytes = checked_read(&mut read, offset, length).await?;
            self.walk.update(&bytes, offset + length == content.size);
            return Ok(None);
        }
        if let Some(body) = self.walk.bodies.get(self.body_index) {
            match body.role {
                Role::Text if self.text.is_none() => {
                    let length = body.end - body.start;
                    let bytes = checked_read(&mut read, body.start, length.min(TEXT_BYTES)).await?;
                    let mut decoder = Decode::default();
                    let decoded = decoder.update(body.encoding, &bytes, length <= TEXT_BYTES);
                    self.invalid_encoding |= decoder.malformed;
                    let text = String::from_utf8_lossy(&decoded);
                    let end = text.floor_char_boundary(text.len().min(TEXT_BYTES as usize));
                    self.text_truncated |= length > TEXT_BYTES || end < text.len();
                    self.text = Some(text[..end].to_owned());
                }
                Role::Text => {}
                Role::Html if self.html.is_some() => {}
                Role::Html | Role::Attachment => {
                    if self.body.is_none() {
                        self.body = Some(PartWork::new(id, self.body_index, body.start)?);
                    }
                    let work = self
                        .body
                        .as_mut()
                        .ok_or_else(|| fail("missing MIME checkpoint"))?;
                    if !work.decoded {
                        work.decode_step(env, body, dry_run, &mut read).await?;
                        return Ok(None);
                    }
                    if work.published.is_none() {
                        work.published = work.staged.publish_step(env, dry_run).await?;
                        return Ok(None);
                    }
                    if !work.cleanup_step(env, dry_run).await? {
                        return Ok(None);
                    }
                    let decoded = work
                        .staged
                        .content()
                        .ok_or_else(|| fail("missing decoded MIME identity"))?;
                    if work.published == Some(Published::Created) {
                        self.extra_written += decoded.size;
                    }
                    if body.role == Role::Html {
                        self.html = Some(decoded);
                    } else {
                        let duplicate = work.published == Some(Published::Present)
                            || self
                                .attachments
                                .iter()
                                .any(|(a, _, _)| a.content == decoded);
                        let blake3 = work.staged.blake3();
                        self.attachments
                            .push((body.attachment(decoded), blake3, duplicate));
                    }
                    self.invalid_encoding |= work.decode.malformed;
                    self.body = None;
                }
            }
            self.body_index += 1;
            return Ok(None);
        }
        let failure = if self.walk.warnings.iter().any(|w| w == "resource_limit") {
            ParseError::ResourceLimit
        } else {
            ParseError::NotMime("no header section".into())
        };
        if self.walk.root_headers.is_empty() {
            return Ok(Some(ParsedMail::buffered(Err(failure))));
        }
        let parsed = pigeon_email::parse(&self.walk.root_headers, source).map(|mut parsed| {
            parsed.message.raw = content;
            parsed.message.text.clone_from(&self.text);
            parsed.message.html.clone_from(&self.html);
            parsed.message.attachments =
                self.attachments.iter().map(|(a, _, _)| a.clone()).collect();
            parsed.message.taxonomy.signals.has_attachments =
                !parsed.message.attachments.is_empty();
            parsed.blobs.clear();
            for warning in &self.walk.warnings {
                if let Some(class) = stable_warning(warning)
                    && !parsed.warnings.contains(&class)
                {
                    parsed.warnings.push(class);
                }
            }
            if self.invalid_encoding && !parsed.warnings.contains(&"invalid_transfer_encoding") {
                parsed.warnings.push("invalid_transfer_encoding");
            }
            if self.text_truncated {
                parsed.warnings.push("text_preview_truncated");
            }
            parsed
        });
        let attachments = self
            .attachments
            .iter()
            .map(|(a, blake3, duplicate)| ImportedAttachment {
                content: a.content.clone(),
                media_type: a.content_type.clone(),
                filename: a.filename.clone(),
                blake3: blake3.clone(),
                duplicate: *duplicate,
            })
            .collect();
        Ok(Some(ParsedMail {
            result: parsed,
            attachments,
            bytes_written: self.extra_written,
        }))
    }

    pub(super) async fn cleanup_step(&mut self, env: &Env) -> Result<bool> {
        if let Some(work) = &mut self.body {
            work.cleanup_step(env, work.dry.is_some()).await
        } else {
            Ok(true)
        }
    }
}

fn stable_warning(class: &str) -> Option<&'static str> {
    match class {
        "resource_limit" => Some("resource_limit"),
        "malformed_part" => Some("malformed_part"),
        "missing_boundary" => Some("missing_boundary"),
        "missing_closing_boundary" => Some("missing_closing_boundary"),
        "truncated_part" => Some("truncated_part"),
        "unknown_transfer_encoding" => Some("unknown_transfer_encoding"),
        _ => None,
    }
}

#[derive(Deserialize, Serialize)]
struct PartWork {
    staged: Staged,
    offset: u64,
    decode: Decode,
    decoded: bool,
    tail: bool,
    tail_length: usize,
    dry: Option<DryDigest>,
    published: Option<Published>,
}

impl PartWork {
    fn new(parent: &str, index: usize, start: u64) -> Result<Self> {
        let id = sha256_hex(format!("mime-part:{parent}:{index}").as_bytes());
        Ok(Self {
            staged: Staged::new(id, MAX_BYTES).ok_or_else(|| fail("invalid MIME checkpoint"))?,
            offset: start,
            decode: Decode::default(),
            decoded: false,
            tail: false,
            tail_length: 0,
            dry: None,
            published: None,
        })
    }

    fn tail_key(&self, slot: bool) -> String {
        format!(
            "{STAGING_PREFIX}{}/tail-{}",
            self.staged.id(),
            u8::from(slot)
        )
    }

    async fn decode_step(
        &mut self,
        env: &Env,
        body: &BodyRange,
        dry_run: bool,
        read: &mut impl AsyncFnMut(u64, u64) -> Result<Vec<u8>>,
    ) -> Result<()> {
        let length = (body.end - self.offset).min(CHUNK_BYTES);
        let input = checked_read(read, self.offset, length).await?;
        let eof = self.offset + length == body.end;
        let decoded = self.decode.update(body.encoding, &input, eof);
        if dry_run {
            let digest = self.dry.get_or_insert_with(Default::default);
            digest.update(&decoded)?;
            if eof {
                let digest = self
                    .dry
                    .take()
                    .ok_or_else(|| fail("missing MIME digest checkpoint"))?;
                let size = digest.sha.bytes() + digest.tail.len() as u64;
                let sha = digest
                    .sha
                    .finish(&digest.tail)
                    .ok_or_else(|| fail("invalid MIME digest"))?;
                self.staged.end_dry_run(size, sha, digest.blake3);
                self.dry = Some(DryDigest::default());
            }
        } else {
            let bucket = env.bucket("DATA")?;
            let mut pending = if self.tail_length > 0 {
                let held = bucket.get(self.tail_key(self.tail)).execute().await?;
                let body = held
                    .as_ref()
                    .and_then(worker::Object::body)
                    .ok_or_else(|| fail("missing decoded MIME window"))?;
                let bytes = body.bytes().await?;
                if bytes.len() != self.tail_length {
                    return Err(fail("decoded MIME window size changed"));
                }
                bytes
            } else {
                Vec::new()
            };
            // A full terminal window can be finalized directly, including its digest.
            pending.extend_from_slice(&decoded);
            let mut windows = pending.as_slice();
            while windows.len() > CHUNK_BYTES as usize {
                let (part, rest) = windows.split_at(CHUNK_BYTES as usize);
                self.staged.push(env, self.staged.offset(), part).await?;
                windows = rest;
            }
            if eof {
                self.staged.end_decoded(env, windows).await?;
                self.tail_length = 0;
            } else {
                // Flip the scratch slot only after the write. A retry after a lost
                // checkpoint still reads the previous tail and overwrites this slot.
                let other = !self.tail;
                if !windows.is_empty() {
                    bucket
                        .put(self.tail_key(other), windows.to_vec())
                        .execute()
                        .await?;
                }
                self.tail = other;
                self.tail_length = windows.len();
            }
        }
        self.offset += length;
        self.decoded = eof;
        Ok(())
    }

    async fn cleanup_step(&mut self, env: &Env, dry_run: bool) -> Result<bool> {
        if dry_run {
            return Ok(true);
        }
        let complete = self.staged.cleanup_raw(env).await?;
        if complete {
            env.bucket("DATA")?
                .delete_multiple(vec![self.tail_key(false), self.tail_key(true)])
                .await?;
        }
        Ok(complete)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct DryDigest {
    sha: BackupDigest,
    blake3: MailBlake3,
    tail: Vec<u8>,
}

impl DryDigest {
    fn update(&mut self, bytes: &[u8]) -> Result<()> {
        self.blake3.update(bytes);
        self.tail.extend_from_slice(bytes);
        let aligned = self.tail.len() / 64 * 64;
        self.sha
            .update(&self.tail[..aligned])
            .ok_or_else(|| fail("invalid MIME digest checkpoint"))?;
        self.tail.drain(..aligned);
        Ok(())
    }
}

async fn checked_read(
    read: &mut impl AsyncFnMut(u64, u64) -> Result<Vec<u8>>,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>> {
    if length == 0 {
        return Ok(Vec::new());
    }
    let bytes = read(offset, length).await?;
    if bytes.len() as u64 != length {
        return Err(fail("historical mail range size changed"));
    }
    Ok(bytes)
}

fn fail(message: &str) -> Error {
    Error::RustError(message.into())
}
