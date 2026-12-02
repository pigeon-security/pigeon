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

use crate::source_retry::{self as retry, Failure, Retrier};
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

    /// The source with `retry` in place of the default (tests use a fake clock).
    pub fn with_retry(mut self, retry: Retrier) -> Self {
        self.retry = retry;
        self
    }

    /// Tests only: the Data Worker at `origin` and the provider at `endpoint`, plain HTTP on
    /// the loopback, in place of the checked `https://` ones [`ManagedSource::new`] took.
    #[doc(hidden)]
    pub fn on_loopback_for_tests(mut self, origin: &str, endpoint: &str) -> Self {
        if origin.starts_with("http://127.0.0.1:") && endpoint.starts_with("http://127.0.0.1:") {
            self.signer = format!("{origin}{}", wire::RUN_PATH);
            endpoint.clone_into(&mut self.provider);
        }
        self
    }

    /// One signed operation; how the Data Worker refused it, when it did.
    fn call(&self, operation: &wire::Read) -> Result<Vec<u8>, Refused> {
        let body = serde_json::to_vec(operation).map_err(|_| Refused::Unread)?;
        let response = self
            .control
            .post(&self.signer)
            .set("content-type", "application/json")
            .set("authorization", &format!("Bearer {}", self.grant))
            .send_bytes(&body)
            .map_err(|e| match e {
                ureq::Error::Status(code, reply) => {
                    let mut body = Vec::new();
                    let _ = reply.into_reader().take(4096).read_to_end(&mut body);
                    Refused::Status(code, body)
                }
                ureq::Error::Transport(t) => Refused::Transport(t.kind()),
            })?;
        if response.status() != 200 {
            return Err(Refused::Status(response.status(), Vec::new()));
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(wire::RESPONSE_MAX as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| Refused::Unread)?;
        if body.len() > wire::RESPONSE_MAX {
            return Err(Refused::Unread);
        }
        Ok(body)
    }

    /// `operation`, tried again per the retrier when the Data Worker answered a throttling or
    /// transient status (429, 5xx) or the request failed in transit.
    fn read(&self, operation: &wire::Read) -> Result<Vec<u8>, Error> {
        self.retry
            .run(None, || self.call(operation).map_err(Refused::failure))
    }

    fn sign(&self, keys: &[String], batch: bool) -> Result<Signed, Error> {
        let invalid = |_| Error::Source("invalid Data Worker source download".into());
        if batch {
            // A failed batch is not tried again here: its first key is then signed alone, with
            // retries, and the rest go in later batches.
            match self.call(&wire::Read::GetMany {
                keys: keys.to_vec(),
            }) {
                Ok(body) => serde_json::from_slice::<wire::Downloads>(&body)
                    .map(|downloads| Signed::Urls(downloads.urls))
                    .map_err(invalid),
                Err(Refused::Status(400, _)) => Ok(Signed::Unsupported),
                Err(_) => Err(Error::Source(
                    "cannot sign a batch of source downloads".into(),
                )),
            }
        } else {
            // A key the Data Worker would refuse is not sent: the same reason, said here.
            if let Some(code) = wire::read_key_refusal(&keys[0]) {
                return Err(Error::Source(format!(
                    "the owning Data Worker cannot sign this source key ({code})"
                )));
            }
            let body = self.read(&wire::Read::Get {
                key: keys[0].clone(),
            })?;
            serde_json::from_slice::<wire::Download>(&body)
                .map(|download| Signed::Urls(vec![download.url]))
                .map_err(invalid)
        }
    }
}

/// How a Data Worker request failed.
enum Refused {
    /// It answered this status, with the start of its body.
    Status(u16, Vec<u8>),
    /// The request failed in transit.
    Transport(ureq::ErrorKind),
    /// Its answer could not be read (or was too large).
    Unread,
}

impl Refused {
    /// The error and verdict: 429 and 5xx are tried again, other statuses fail at once. The
    /// text keeps the status and the Data Worker's reason code, never an object key.
    fn failure(self) -> Failure {
        match self {
            Refused::Status(code, body) => Failure {
                error: Error::Source(format!(
                    "the owning Data Worker refused a source read ({})",
                    pigeon_ingest::managed_destination::refusal(code, &body)
                )),
                verdict: retry::worker_verdict(code),
                retry_after_ms: None,
            },
            Refused::Transport(kind) => Failure {
                error: Error::Source(format!(
                    "cannot reach the owning Data Worker for a source read: {kind}"
                )),
                verdict: retry::transport_verdict(kind),
                retry_after_ms: None,
            },
            Refused::Unread => Failure::fatal(Error::Source(
                "cannot read the Data Worker's source response".into(),
            )),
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
        let body = self.read(&operation)?;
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

    fn head_object(&self, key: &str) -> Result<Option<Object>, Error> {
        let body = self.read(&wire::Read::Head { key: key.into() })?;
        let object: Option<s3::Object> = serde_json::from_slice(&body)
            .map_err(|_| Error::Source("invalid Data Worker source HEAD response".into()))?;
        match object {
            Some(object) if object.key == key => Ok(Some(Object {
                key: object.key,
                size: object.size,
                etag: Some(object.etag).filter(|value| !value.is_empty()),
                modified: Some(object.last_modified).filter(|value| !value.is_empty()),
            })),
            Some(_) => Err(Error::Source(
                "source HEAD returned a different object".into(),
            )),
            None => Ok(None),
        }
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
