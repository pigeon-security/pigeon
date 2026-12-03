//! Resumable staging of historical mail whose content address is not known until EOF.
use pigeon_email::ContentRef;
use pigeon_ingest::{
    backup_digest::BackupDigest,
    datastore,
    immutable_multipart::{MAX_BYTES, PART_BYTES, Started},
    mail_digest::MailBlake3,
};
use serde::{Deserialize, Serialize};
use worker::{Bucket, Env, Error, Range, Result};

use crate::{
    immutable_multipart::MailUpload,
    mail::{ParsedMail, Published},
    managed_dest, store,
};

/// These private scratch objects are excluded from B2 backup.
pub(crate) const STAGING_PREFIX: &str = "mail-import-staging/";
pub(crate) const CHUNK_BYTES: u64 = 1024 * 1024;

/// One message at a time per run. All writes are replayable if an alarm or upload
/// request dies before persisting this checkpoint.
#[derive(Deserialize, Serialize)]
pub(crate) struct Staged {
    id: String,
    size: u64,
    offset: u64,
    digest: BackupDigest,
    #[serde(default)]
    blake3: MailBlake3,
    sha256: Option<String>,
    next_part: u32,
    published: Option<Published>,
    cleaned_through: u64,
    #[serde(default)]
    multipart_released: bool,
    #[serde(default)]
    has_scratch: bool,
    #[serde(default)]
    parse: Option<Box<crate::mail_large_mime::Extraction>>,
}

impl Staged {
    pub(crate) fn new(id: String, size: u64) -> Option<Self> {
        if !valid_digest(&id) || !(1..=MAX_BYTES).contains(&size) {
            return None;
        }
        Some(Self {
            id,
            size,
            offset: 0,
            digest: BackupDigest::default(),
            blake3: MailBlake3::default(),
            sha256: None,
            next_part: 0,
            published: None,
            cleaned_through: 0,
            multipart_released: false,
            has_scratch: true,
            parse: None,
        })
    }

    /// Parses a retained blob without reopening publication or creating raw scratch.
    pub(crate) fn held(id: String, content: ContentRef) -> Option<Self> {
        let mut staged = Self::new(id, content.size)?;
        staged.offset = content.size;
        staged.sha256 = Some(content.sha256);
        staged.published = Some(Published::Present);
        staged.has_scratch = false;
        Some(staged)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    pub(crate) fn blake3(&self) -> String {
        self.blake3.finish()
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn content(&self) -> Option<ContentRef> {
        Some(ContentRef {
            sha256: self.sha256.clone()?,
            size: self.size,
        })
    }

    fn chunk_key(&self, offset: u64) -> String {
        format!("{STAGING_PREFIX}{}/{:08}", self.id, offset / CHUNK_BYTES)
    }

    pub(crate) async fn push(&mut self, env: &Env, offset: u64, bytes: &[u8]) -> Result<()> {
        self.accept_chunk(env, offset, bytes, false).await
    }

    pub(crate) async fn accept_chunk(
        &mut self,
        env: &Env,
        offset: u64,
        bytes: &[u8],
        dry_run: bool,
    ) -> Result<()> {
        if !offset.is_multiple_of(CHUNK_BYTES)
            || offset > self.offset
            || offset >= self.size
            || offset < self.cleaned_through
            || bytes.len() as u64 != CHUNK_BYTES.min(self.size - offset)
        {
            return Err(fail("invalid historical mail chunk"));
        }
        if dry_run {
            self.has_scratch = false;
        } else {
            let key = self.chunk_key(offset);
            let sha = datastore::sha256_hex(bytes);
            store::publish(env, &key, bytes, &sha, false).await?;
        }
        if offset == self.offset {
            self.blake3.update(bytes);
            self.offset += bytes.len() as u64;
            if self.offset == self.size {
                self.sha256 = Some(
                    self.digest
                        .clone()
                        .finish(bytes)
                        .ok_or_else(|| fail("invalid historical mail final digest"))?,
                );
            } else {
                self.digest
                    .update(bytes)
                    .ok_or_else(|| fail("invalid historical mail digest checkpoint"))?;
            }
        }
        Ok(())
    }

    pub(crate) async fn read(&self, bucket: &Bucket, offset: u64, length: u64) -> Result<Vec<u8>> {
        read_scratch(bucket, &self.id, self.offset, offset, length).await
    }

    /// Completes a dynamically sized decoded part, after its aligned windows.
    pub(crate) async fn end_decoded(&mut self, env: &Env, tail: &[u8]) -> Result<()> {
        let size = self.offset + tail.len() as u64;
        if tail.is_empty() {
            self.size = size;
            self.sha256 = self.digest.clone().finish(&[]);
            return Ok(());
        }
        self.size = size;
        self.push(env, self.offset, tail).await
    }

    pub(crate) fn end_dry_run(&mut self, size: u64, sha256: String, blake3: MailBlake3) {
        self.size = size;
        self.offset = size;
        self.sha256 = Some(sha256);
        self.blake3 = blake3;
        self.has_scratch = false;
    }

    /// Do at most one immutable multipart operation and one part read. On a lost reply the
    /// next attempt checks the real upload checkpoint, so it cannot publish a second blob.
    pub(crate) async fn publish_step(
        &mut self,
        env: &Env,
        dry_run: bool,
    ) -> Result<Option<Published>> {
        if self.published.is_some() {
            return Ok(self.published);
        }
        let content = self
            .content()
            .ok_or_else(|| fail("historical mail has not reached EOF"))?;
        let bucket = env.bucket("DATA")?;
        let key = content.key();
        let published = if dry_run {
            if matches_blob(&bucket, &content).await? {
                Published::Present
            } else {
                Published::WouldCreate
            }
        } else if self.size <= PART_BYTES {
            let raw = self.read(&bucket, 0, self.size).await?;
            if datastore::sha256_hex(&raw) != content.sha256 {
                return Err(fail("historical mail staging digest changed"));
            }
            store::publish(env, &key, &raw, &content.sha256, false).await?
        } else {
            let upload = MailUpload::new(env, &key, self.size, &self.id)?;
            if self.next_part == 0 {
                match upload.start().await? {
                    Started::Open => {
                        self.next_part = 1;
                        return Ok(None);
                    }
                    Started::Published => Published::Created,
                    Started::Exists if matches_blob(&bucket, &content).await? => Published::Present,
                    _ => return Err(fail("historical mail multipart upload could not start")),
                }
            } else {
                let offset = (u64::from(self.next_part) - 1) * PART_BYTES;
                if offset < self.size {
                    let bytes = self
                        .read(&bucket, offset, PART_BYTES.min(self.size - offset))
                        .await?;
                    upload.part(self.next_part, bytes).await?;
                    self.next_part += 1;
                    return Ok(None);
                }
                if upload.complete().await? {
                    Published::Created
                } else if matches_blob(&bucket, &content).await? {
                    Published::Present
                } else {
                    return Err(fail("historical mail blob could not be verified"));
                }
            }
        };
        self.published = Some(published);
        Ok(Some(published))
    }

    /// Completes MIME extraction against private raw scratch, or against the published blob
    /// when available. Reads are bounded and an incomplete result needs a checkpoint.
    pub(crate) async fn finish(
        &mut self,
        env: &Env,
        source: pigeon_email::Source,
        dry_run: bool,
    ) -> Result<Option<crate::mail::Imported>> {
        let bucket = env.bucket("DATA")?;
        let id = self.id.clone();
        let size = self.size;
        self.finish_from(env, source, dry_run, async |offset, length| {
            read_scratch(&bucket, &id, size, offset, length).await
        })
        .await
    }

    /// Dry runs read pinned source ranges directly and never create scratch payloads.
    pub(crate) async fn finish_from(
        &mut self,
        env: &Env,
        source: pigeon_email::Source,
        dry_run: bool,
        read: impl AsyncFnMut(u64, u64) -> Result<Vec<u8>>,
    ) -> Result<Option<crate::mail::Imported>> {
        let content = self
            .content()
            .ok_or_else(|| fail("historical mail has not reached EOF"))?;
        let published = self
            .published
            .ok_or_else(|| fail("historical mail is not published"))?;
        let Some(mime) = self
            .finish_parse(env, source.clone(), dry_run, read)
            .await?
        else {
            return Ok(None);
        };
        let runtime = if dry_run {
            store::Runtime::dry_run(env)
        } else {
            store::Runtime::new(env)
        };
        crate::mail::import_prepared(
            &runtime,
            content,
            source,
            published,
            mime,
            self.blake3(),
            &store::now_rfc3339(),
        )
        .await
        .map(Some)
        .map_err(fail)
    }

    pub(crate) async fn finish_parse(
        &mut self,
        env: &Env,
        source: pigeon_email::Source,
        dry_run: bool,
        read: impl AsyncFnMut(u64, u64) -> Result<Vec<u8>>,
    ) -> Result<Option<ParsedMail>> {
        let content = self
            .content()
            .ok_or_else(|| fail("historical mail has not reached EOF"))?;
        let extraction = self.parse.get_or_insert_with(Default::default);
        extraction
            .step(env, &self.id, content, source, dry_run, read)
            .await
    }

    pub(crate) async fn cleanup_step(&mut self, env: &Env) -> Result<bool> {
        if let Some(extraction) = &mut self.parse
            && !extraction.cleanup_step(env).await?
        {
            return Ok(false);
        }
        self.cleanup_raw(env).await
    }

    pub(super) async fn cleanup_raw(&mut self, env: &Env) -> Result<bool> {
        if !self.has_scratch {
            return Ok(true);
        }
        if !self.multipart_released
            && self.size > PART_BYTES
            && let Some(content) = self.content()
        {
            MailUpload::new(env, &content.key(), self.size, &self.id)?
                .release()
                .await?;
            self.multipart_released = true;
        }
        // Include the first unacknowledged chunk. A Worker can die after writing it,
        // before saving the new offset to Durable Object storage.
        let end = self.offset.min(self.size.saturating_sub(1));
        let keys: Vec<_> = (0..128)
            .map(|i| self.cleaned_through + i * CHUNK_BYTES)
            .take_while(|&offset| offset <= end)
            .map(|offset| self.chunk_key(offset))
            .collect();
        if !keys.is_empty() {
            let count = keys.len() as u64;
            env.bucket("DATA")?.delete_multiple(keys).await?;
            self.cleaned_through += count * CHUNK_BYTES;
        }
        Ok(self.cleaned_through > end)
    }
}

async fn read_scratch(
    bucket: &Bucket,
    id: &str,
    staged_bytes: u64,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>> {
    if length > PART_BYTES
        || offset
            .checked_add(length)
            .is_none_or(|end| end > staged_bytes)
    {
        return Err(fail("invalid historical mail staging range"));
    }
    let end = offset + length;
    let mut read = offset;
    let mut joined = Vec::with_capacity(length as usize);
    while read < end {
        let index = read / CHUNK_BYTES;
        let inner = read % CHUNK_BYTES;
        let amount = (CHUNK_BYTES - inner).min(end - read);
        let object = bucket
            .get(format!("{STAGING_PREFIX}{id}/{index:08}"))
            .range(Range::OffsetWithLength {
                offset: inner,
                length: amount,
            })
            .execute()
            .await?;
        let body = object
            .as_ref()
            .and_then(worker::Object::body)
            .ok_or_else(|| fail("historical mail staging range is missing"))?;
        let bytes = body.bytes().await?;
        if bytes.len() as u64 != amount {
            return Err(fail("historical mail staging range has a different size"));
        }
        joined.extend_from_slice(&bytes);
        read += amount;
    }
    Ok(joined)
}

fn valid_digest(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn matches_blob(bucket: &Bucket, content: &ContentRef) -> Result<bool> {
    let Some(held) = bucket.head(content.key()).await? else {
        return Ok(false);
    };
    if managed_dest::head_of(&held)?.matches_bytes(content.size, &content.sha256, None) {
        Ok(true)
    } else {
        Err(fail("historical mail blob identity differs"))
    }
}

fn fail(message: &str) -> Error {
    Error::RustError(message.into())
}
