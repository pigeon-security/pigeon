//! The owning Data Worker authorizes source reads without giving this runner a provider key.
//!
//! Connections to the Data Worker and to the provider are kept and reused across the engine's
//! threads, and downloads are signed ahead in batches of the listing's next keys
//! (docs/plans/ingest-bytes.md): one Worker request per batch rather than per object.

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pigeon_core::s3::{self, Listing};
use pigeon_ingest::{
    Error,
    engine::{Object, Page, Source},
    managed_destination::valid_origin,
    source_credentials as wire,
    timing::{ManagedSourceTimings, Stage, Stages},
};

use crate::source_retry::{self as retry, Failure, Retrier, Verdict};
use crate::source_signing::{PARALLEL, Signed, SigningQueue};

pub struct ManagedSource {
    signer: String,
    grant: String,
    provider: String,
    bucket: String,
    control: ureq::Agent,
    download: ureq::Agent,
    signing: SigningQueue,
    /// Throttling and transient answers are tried again (see [`crate::source_retry`]).
    retry: Retrier,
}

/// An agent that keeps an idle connection per host for each of the engine's threads (ureq keeps
/// one by default, so most requests would open a new TLS connection).
fn agent(read: Duration, pool: usize) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(read)
        .timeout_write(read)
        .max_idle_connections(2 * pool)
        .max_idle_connections_per_host(pool)
        .build()
}

impl ManagedSource {
    pub fn new(source: wire::RunnerSource, endpoint: &str, bucket: &str) -> Result<Self, Error> {
        if !valid_origin(&source.origin)
            || !valid_origin(endpoint)
            || source.grant.is_empty()
            || source.grant.len() > wire::REQUEST_MAX
        {
            return Err(Error::Config("invalid owning-account source".into()));
        }
        Ok(Self {
            signer: format!("{}{}", source.origin, wire::RUN_PATH),
            grant: source.grant,
            provider: endpoint.to_owned(),
            bucket: bucket.to_owned(),
            control: agent(Duration::from_secs(90), PARALLEL + 1),
            download: agent(Duration::from_secs(90), crate::POOL_PER_HOST),
            signing: SigningQueue::new(PARALLEL),
            retry: Retrier::default(),
        })
    }

    /// One signed operation; the HTTP status when the Data Worker refused it.
    fn call(&self, operation: &wire::Read) -> Result<Vec<u8>, Option<u16>> {
        let body = serde_json::to_vec(operation).map_err(|_| None)?;
        let response = self
            .control
            .post(&self.signer)
            .set("content-type", "application/json")
            .set("authorization", &format!("Bearer {}", self.grant))
            .send_bytes(&body)
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => Some(code),
                ureq::Error::Transport(_) => None,
            })?;
        if response.status() != 200 {
            return Err(Some(response.status()));
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(wire::RESPONSE_MAX as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| None)?;
        if body.len() > wire::RESPONSE_MAX {
            return Err(None);
        }
        Ok(body)
    }

    fn read(&self, operation: wire::Read) -> Result<Vec<u8>, Error> {
        self.call(&operation).map_err(|status| match status {
            Some(_) => Error::Source("the owning Data Worker refused a source read".into()),
            None => Error::Source("cannot read the Data Worker's source response".into()),
        })
    }

    fn sign(&self, keys: &[String], batch: bool) -> Result<Signed, Error> {
        let invalid = |_| Error::Source("invalid Data Worker source download".into());
        if batch {
            match self.call(&wire::Read::GetMany {
                keys: keys.to_vec(),
            }) {
                Ok(body) => serde_json::from_slice::<wire::Downloads>(&body)
                    .map(|downloads| Signed::Urls(downloads.urls))
                    .map_err(invalid),
                Err(Some(400)) => Ok(Signed::Unsupported),
                Err(_) => Err(Error::Source(
                    "cannot sign a batch of source downloads".into(),
                )),
            }
        } else {
            let body = self.read(wire::Read::Get {
                key: keys[0].clone(),
            })?;
            serde_json::from_slice::<wire::Download>(&body)
                .map(|download| Signed::Urls(vec![download.url]))
                .map_err(invalid)
        }
    }
}

struct FirstBody {
    inner: Box<dyn Read + Send>,
    headers: Option<Instant>,
    stages: Arc<Stages>,
}

impl Read for FirstBody {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let bytes = self.inner.read(buffer)?;
        if !buffer.is_empty()
            && let Some(headers) = self.headers.take()
        {
            self.stages
                .add(Stage::SourceFirstBody, elapsed_us(headers), bytes as u64);
        }
        Ok(bytes)
    }
}

fn elapsed_us(start: Instant) -> u64 {
    start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

impl Source for ManagedSource {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let operation = wire::Read::List {
            after: after.map(str::to_owned),
            cursor: token.map(str::to_owned),
        };
        // A listing the Data Worker (or the provider behind it) answered with a throttling or
        // transient status is tried again; its other failures read as before.
        let body = self.retry.run(None, || {
            self.call(&operation).map_err(|status| Failure {
                error: match status {
                    Some(_) => Error::Source("the owning Data Worker refused a source read".into()),
                    None => Error::Source("cannot read the Data Worker's source response".into()),
                },
                verdict: status.map_or(Verdict::Fatal, |code| retry::status_verdict(code, "")),
                retry_after_ms: None,
            })
        })?;
        let listing: Listing = serde_json::from_slice(&body)
            .map_err(|_| Error::Source("invalid Data Worker source listing".into()))?;
        self.signing
            .listed(listing.objects.iter().map(|object| object.key.as_str()));
        Ok(Page {
            objects: listing
                .objects
                .into_iter()
                .map(|object| Object {
                    key: object.key,
                    size: object.size,
                    etag: Some(object.etag).filter(|value| !value.is_empty()),
                    modified: Some(object.last_modified).filter(|value| !value.is_empty()),
                })
                .collect(),
            next: listing.next,
        })
    }

    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        self.open_at(key, 0)
    }

    fn managed_source_timings(&self) -> Option<ManagedSourceTimings> {
        Some(self.signing.stages().managed_source())
    }

    /// The object from `offset` on: a `Range` request on a freshly signed URL (the range is not
    /// part of the signature), answered 206 from exactly that byte. A throttling or transient
    /// answer is tried again, each try with a URL from the signing queue (a fresh one once the
    /// last has aged out), before the read fails.
    fn open_at(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>, Error> {
        self.retry.run(Some(key), || self.try_open_at(key, offset))
    }

    fn source_retries(&self) -> pigeon_ingest::timing::SourceRetries {
        self.retry.stats()
    }
}

impl ManagedSource {
    /// One signed GET of `key` from `offset`: the open stream, or why it failed.
    fn try_open_at(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>, Failure> {
        let url = self
            .signing
            .url(key, |keys, batch| self.sign(keys, batch))
            .map_err(Failure::fatal)?;
        let path = s3::object_path(&self.bucket, key);
        let expected = format!("{}{path}?", self.provider);
        if !url.starts_with(&expected) {
            return Err(Failure::fatal(Error::Source(
                "the signed download was outside the approved object".into(),
            )));
        }
        let mut request = self.download.get(&url);
        if offset > 0 {
            request = request.set("range", &format!("bytes={offset}-"));
        }
        let requested = Instant::now();
        let response = request.call();
        self.signing
            .stages()
            .add(Stage::SourceProviderHeaders, elapsed_us(requested), 0);
        let headers = Instant::now();
        let response = response.map_err(|e| match e {
            ureq::Error::Status(code, response) => {
                let retry_after_ms = retry::retry_after_ms(response.header("retry-after"));
                let mut body = String::new();
                let _ = response.into_reader().take(4096).read_to_string(&mut body);
                Failure {
                    error: Error::Source(format!(
                        "the source provider refused the signed download: HTTP {code}"
                    )),
                    verdict: retry::status_verdict(code, &body),
                    retry_after_ms,
                }
            }
            ureq::Error::Transport(t) => Failure {
                error: Error::Source(format!("the signed download failed: {}", t.kind())),
                verdict: retry::transport_verdict(t.kind()),
                retry_after_ms: None,
            },
        })?;
        let expected = if offset > 0 { 206 } else { 200 };
        let from_offset = offset == 0
            || response
                .header("content-range")
                .and_then(|r| r.strip_prefix("bytes "))
                .and_then(|r| r.split('-').next())
                .and_then(|start| start.trim().parse::<u64>().ok())
                == Some(offset);
        if response.status() != expected || !from_offset {
            return Err(Failure::fatal(Error::Source(format!(
                "unexpected response from the source provider: HTTP {}",
                response.status()
            ))));
        }
        Ok(Box::new(FirstBody {
            inner: response.into_reader(),
            headers: Some(headers),
            stages: Arc::clone(self.signing.stages()),
        }))
    }
}
