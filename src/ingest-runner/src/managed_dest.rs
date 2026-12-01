//! Transport backed by the instance's Data Worker and an expiring run grant.

use std::{
    io::Read,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use pigeon_ingest::batch::{Batcher, Small};

use pigeon_ingest::{
    Error,
    decide::Head,
    engine::Dest,
    managed_destination as wire,
    metrics::Metrics,
    unchanged::{self, Known},
};

use crate::source_retry::{self as retry, Failure, Retrier, Verdict};

/// A write the Data Worker answered with a busy or transient status (a 503 `run write budget is
/// busy` or Cloudflare's 1102, another 5xx), or that failed in transit, is sent again per the
/// runner's [`Retrier`] (backoff with jitter, six tries, about a minute at most), so a burst of
/// D1 or Worker errors under load does not fail the file (docs/plans/ingest-retry.md; 306 files
/// of a willowgraysen run failed with HTTP 500 in two bursts, 22 of a dawnajones run with a 503
/// `run write budget is busy` inside a `put-many` reply). Every write is create-only or idempotent, so sending one twice is safe. A 429 is the run's
/// budget spent ([`Error::Exhausted`]), never tried again; nor is any other 4xx.
fn retryable(code: u16) -> Option<Verdict> {
    Some(retry::worker_verdict(code)).filter(|v| code != 429 && *v != Verdict::Fatal)
}

/// How one try of a `put-many` ended, short of items to send again.
enum Batch {
    /// Every item has its answer.
    Done,
    /// The request's own answer, neither 200 nor busy: it stands for every item left.
    Answer(Box<Result<ureq::Response, ureq::Error>>),
    /// The request failed for good: so does every item left.
    Failed(Error),
}

pub struct ManagedDest {
    target: String,
    grant: String,
    agent: ureq::Agent,
    /// Multipart parts uploading now and at most (docs/plans/ingest-head-of-line.md).
    parts: pigeon_ingest::immutable_multipart::PartGauge,
    /// Small payload writes sent together by `put-many` (docs/plans/ingest-fast-small.md,
    /// slice 2c), while the Data Worker knows it.
    batcher: Batcher,
    batching: AtomicBool,
    /// Busy and transient answers are tried again (see [`retryable`]).
    retry: Retrier,
}

/// `put-many` requests in flight at once: with hundreds of worker threads writing small
/// payloads, the rest queue behind them and go in the next batches.
const PUT_MANY_SENDERS: usize = 16;

impl ManagedDest {
    pub fn new(dest: wire::Destination) -> Result<Self, Error> {
        if !wire::valid_origin(&dest.origin) || dest.grant.is_empty() || dest.grant.len() > 2048 {
            return Err(Error::Config("invalid managed destination".into()));
        }
        Ok(Self {
            target: format!("{}{}", dest.origin, wire::PATH),
            grant: dest.grant,
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(20))
                .timeout(Duration::from_secs(90))
                .max_idle_connections(2 * crate::POOL_PER_HOST)
                .max_idle_connections_per_host(crate::POOL_PER_HOST)
                .build(),
            parts: Default::default(),
            batcher: Batcher::new(PUT_MANY_SENDERS, wire::PUT_MANY, wire::PUT_MANY_BYTES),
            batching: AtomicBool::new(true),
            retry: Retrier::default().named("destination"),
        })
    }

    /// The destination with `retry` in place of the default (tests use a fake clock).
    pub fn with_retry(mut self, retry: Retrier) -> Self {
        self.retry = retry.named("destination");
        self
    }

    /// Tests only: the Data Worker at `origin`, plain HTTP on the loopback, in place of the
    /// checked `https://` one [`ManagedDest::new`] took.
    #[doc(hidden)]
    pub fn on_loopback_for_tests(mut self, origin: &str) -> Self {
        if origin.starts_with("http://127.0.0.1:") {
            self.target = format!("{origin}{}", wire::PATH);
        }
        self
    }

    /// `attempt`'s answer, sent again while it is busy or transient ([`retryable`]); any other
    /// answer is handed back as it came. Fails with the last refusal once the tries are spent.
    fn send(
        &self,
        request: impl Fn() -> ureq::Request,
        body: &[u8],
    ) -> Result<Result<ureq::Response, ureq::Error>, Error> {
        self.retry.run(None, || match request().send_bytes(body) {
            Err(ureq::Error::Status(code, reply)) if retryable(code).is_some() => {
                let verdict = retryable(code).unwrap_or(Verdict::Transient);
                let retry_after_ms = retry::retry_after_ms(reply.header("retry-after"));
                Err(Failure {
                    error: Error::Dest(format!(
                        "managed destination refused {}",
                        Self::refused(code, reply)
                    )),
                    verdict,
                    retry_after_ms,
                })
            }
            Err(ureq::Error::Transport(t))
                if retry::transport_verdict(t.kind()) != Verdict::Fatal =>
            {
                Err(Failure {
                    error: Error::Dest(format!("managed destination request failed: {}", t.kind())),
                    verdict: Verdict::Transient,
                    retry_after_ms: None,
                })
            }
            other => Ok(other),
        })
    }

    fn request(&self, op: &str, key: &str) -> ureq::Request {
        self.agent
            .post(&self.target)
            .set("authorization", &format!("Bearer {}", self.grant))
            .set(wire::OPERATION, op)
            .set(wire::OBJECT, key)
    }

    /// The reason in a refusal's body, bounded and made safe ([`wire::refusal`]).
    fn refused(status: u16, reply: ureq::Response) -> String {
        let mut body = Vec::new();
        let _ = reply.into_reader().take(4096).read_to_end(&mut body);
        wire::refusal(status, &body)
    }

    fn check(result: Result<ureq::Response, ureq::Error>) -> Result<Option<ureq::Response>, Error> {
        match result {
            Ok(reply) if matches!(reply.status(), 200 | 201) => Ok(Some(reply)),
            Err(ureq::Error::Status(404, _)) => Ok(None),
            // The run's grant is spent: the engine stops for a continuation.
            Err(ureq::Error::Status(429, _)) => Err(Error::Exhausted),
            Err(ureq::Error::Status(status, reply)) => Err(Error::Dest(format!(
                "managed destination refused {}",
                Self::refused(status, reply)
            ))),
            Err(ureq::Error::Transport(t)) => Err(Error::Dest(format!(
                "managed destination request failed: {}",
                t.kind()
            ))),
            Ok(reply) => Err(Error::Dest(format!(
                "managed destination answered HTTP {}",
                reply.status()
            ))),
        }
    }

    fn stage_request(
        &self,
        op: &str,
        key: &str,
        sha: &str,
        field: Option<(&str, &str)>,
        bytes: &[u8],
    ) -> Result<serde_json::Value, Error> {
        self.stage_request_with(op, key, sha, field, None, bytes)
    }

    /// [`ManagedDest::stage_request`] with a part's prefix state, when it has one. Answers the
    /// receipt, which has a `state`.
    fn stage_request_with(
        &self,
        op: &str,
        key: &str,
        sha: &str,
        field: Option<(&str, &str)>,
        prefix: Option<&str>,
        bytes: &[u8],
    ) -> Result<serde_json::Value, Error> {
        use pigeon_ingest::immutable_multipart::{
            PREFIX_HEADER, STARTING_PAUSES_MS, initiation_pending,
        };
        // A 409 is the Worker asking for the same request again soon. A 5xx or a failure in
        // transit is a burst of D1, R2 or Worker errors, tried again per the retrier
        // ([`retryable`]). Every multipart request is idempotent: a part sent twice is stored
        // once, and a completion sent again after it published answers `published`.
        let mut conflicts = 0;
        let mut starting = STARTING_PAUSES_MS.iter();
        let malformed = || Error::Dest("invalid managed multipart receipt".into());
        let refused = |failure: String| Error::Dest(format!("managed {op} {failure}"));
        self.retry.run(None, || {
            loop {
                let mut request = self.request(op, key).set(wire::SHA256, sha);
                if let Some((name, value)) = field {
                    request = request.set(name, value);
                }
                if let Some(prefix) = prefix {
                    request = request.set(PREFIX_HEADER, prefix);
                }
                return match request.send_bytes(bytes) {
                    Ok(response) if response.status() == 200 => {
                        let body = Self::read(response, 1024).map_err(Failure::fatal)?;
                        let receipt: serde_json::Value = serde_json::from_slice(&body)
                            .map_err(|_| Failure::fatal(malformed()))?;
                        if !receipt["state"].is_string() {
                            return Err(Failure::fatal(malformed()));
                        }
                        Ok(receipt)
                    }
                    Ok(response) => Err(Failure::fatal(refused(format!(
                        "answered HTTP {}",
                        response.status()
                    )))),
                    Err(ureq::Error::Status(409, reply)) => {
                        let mut body = Vec::new();
                        let _ = reply.into_reader().take(4096).read_to_end(&mut body);
                        // Another initiation of the same slot (often this start's own earlier
                        // try, timed out) holds it: the Worker reclaims it after its lease, so
                        // wait that out ([`STARTING_PAUSES_MS`]) rather than fail the file.
                        if op == "multipart-start" && initiation_pending(409, &body) {
                            if let Some(pause) = starting.next() {
                                std::thread::sleep(Duration::from_millis(*pause));
                                continue;
                            }
                        } else if conflicts < 2 {
                            std::thread::sleep(Duration::from_millis(250 << conflicts));
                            conflicts += 1;
                            continue;
                        }
                        Err(Failure::fatal(refused(format!(
                            "refused {}",
                            wire::refusal(409, &body)
                        ))))
                    }
                    Err(ureq::Error::Status(status, reply)) => {
                        let retry_after_ms = retry::retry_after_ms(reply.header("retry-after"));
                        let error = refused(format!("refused {}", Self::refused(status, reply)));
                        Err(match retryable(status) {
                            Some(verdict) => Failure {
                                error,
                                verdict,
                                retry_after_ms,
                            },
                            None => Failure::fatal(error),
                        })
                    }
                    Err(ureq::Error::Transport(t)) => Err(Failure {
                        error: refused(format!("request failed: {}", t.kind())),
                        verdict: retry::transport_verdict(t.kind()),
                        retry_after_ms: None,
                    }),
                };
            }
        })
    }

    fn put_multipart(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        sha: &str,
    ) -> Result<(), Error> {
        use pigeon_ingest::immutable_multipart::{MAX_BYTES, PARALLEL, send_parts};

        if size > MAX_BYTES || key != pigeon_ingest::blob_key(sha) {
            return Err(Error::Dest(
                "payload is outside managed multipart limits".into(),
            ));
        }
        let receipt = self.stage_request(
            "multipart-start",
            key,
            sha,
            Some(("x-ingest-size", &size.to_string())),
            &[],
        )?;
        if receipt["state"] == "published" {
            self.stage_request("multipart-complete", key, sha, None, &[])?;
            return Err(Error::Exists);
        }
        // A Data Worker that verifies chained part states takes parts concurrently; an older
        // one answers no `parallel` and takes them in order.
        let parallel = receipt["parallel"]
            .as_u64()
            .unwrap_or(1)
            .clamp(1, u64::from(PARALLEL)) as usize;
        send_parts(
            body,
            size,
            parallel,
            &self.parts,
            &|number, prefix, part| {
                self.stage_request_with(
                    "multipart-part",
                    key,
                    sha,
                    Some(("x-ingest-part", &number.to_string())),
                    prefix,
                    part,
                )
                .map(|_| ())
            },
        )?;
        // The end of the body: a verified re-read of the source (`engine::Verify`) fails here
        // when its bytes are not those hashed.
        if body.read(&mut [0]).map_err(|e| {
            Error::Dest(format!(
                "could not verify the managed payload: {}",
                wire::safe_detail(&e.to_string())
            ))
        })? != 0
        {
            return Err(Error::Dest(
                "managed payload exceeds its expected length".into(),
            ));
        }
        self.complete(key, sha)
    }

    /// `multipart-complete` of the blob `key`. A 412 says the key already holds an object (a
    /// completion tried again after its first try published through another path, or another
    /// run's write of the same blob): when it holds these bytes' SHA-256 the blob is stored,
    /// [`Error::Exists`] as a create-only write answers; otherwise the 412 stands.
    fn complete(&self, key: &str, sha: &str) -> Result<(), Error> {
        match self.stage_request("multipart-complete", key, sha, None, &[]) {
            Ok(_) => Ok(()),
            Err(Error::Dest(text)) if text.contains("refused HTTP 412") => match self.head(key)? {
                Some(found) if found.sha256.as_deref() == Some(sha) => Err(Error::Exists),
                _ => Err(Error::Dest(text)),
            },
            Err(e) => Err(e),
        }
    }

    /// One `put-many` request for `items`. The request is tried again per the retrier after a
    /// busy or transient answer or a failure in transit, and so is each item the Data Worker
    /// answered busy or transient on its own (a 503 `run write budget is busy`): those go again
    /// together, the others keep their answers (each write is create-only, so sending one twice
    /// is safe). Answers each item's result; [`Error::NotBuilt`] for all of them when this Data
    /// Worker does not know `put-many` (an older one), after which every write goes alone.
    fn send_many(&self, items: &[Small]) -> Vec<Result<(), Error>> {
        let mut results: Vec<Option<Result<(), Error>>> = vec![None; items.len()];
        let mut pending: Vec<usize> = (0..items.len()).collect();
        let sent = self.retry.run(None, || {
            let framed: Vec<(wire::PutItem, &[u8])> = pending
                .iter()
                .map(|&i| {
                    let s = &items[i];
                    (
                        wire::PutItem {
                            key: s.key.clone(),
                            sha256: s.sha256.clone(),
                            blake3: s.blake3.clone(),
                            size: s.bytes.len() as u64,
                        },
                        s.bytes.as_slice(),
                    )
                })
                .collect();
            let body = wire::encode_put_many(&framed);
            let reply = match self.send(|| self.request("put-many", ""), &body) {
                Ok(reply) => reply,
                // The request's own retries are spent: so are the items'.
                Err(e) => return Ok(Batch::Failed(e)),
            };
            let answer = match reply {
                Ok(reply) if reply.status() == 200 => Self::read(reply, wire::PUT_MANY_REPLY)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<wire::PutManyReply>(&b).ok())
                    .filter(|answer| answer.results.len() == pending.len()),
                other => return Ok(Batch::Answer(Box::new(other))),
            };
            let Some(answer) = answer else {
                return Ok(Batch::Failed(Error::Dest(
                    "invalid managed payload batch reply".into(),
                )));
            };
            let mut again = Vec::new();
            let mut last = None;
            let mut verdict = Verdict::Transient;
            for (&i, result) in pending.iter().zip(&answer.results) {
                match retryable(result.status) {
                    Some(v) => {
                        again.push(i);
                        last = Some(result.outcome());
                        if v == Verdict::Throttled {
                            verdict = v;
                        }
                    }
                    None => results[i] = Some(result.outcome()),
                }
            }
            pending = again;
            match last {
                Some(Err(error)) => Err(Failure {
                    error,
                    verdict,
                    retry_after_ms: None,
                }),
                _ => Ok(Batch::Done),
            }
        });
        // What became of the items still pending: the batch request's own answer, or the last
        // busy answer once their retries were spent.
        let rest: Result<(), Error> = match sent {
            Ok(Batch::Done) => Ok(()),
            Ok(Batch::Failed(e)) | Err(e) => Err(e),
            Ok(Batch::Answer(answer))
                if matches!(*answer, Err(ureq::Error::Status(400 | 403 | 404 | 413, _))) =>
            {
                // An older Data Worker refuses the operation it does not know.
                self.batching.store(false, Ordering::SeqCst);
                Err(Error::NotBuilt("put-many"))
            }
            Ok(Batch::Answer(other)) => match Self::check(*other) {
                Err(e) => Err(e),
                Ok(_) => Err(Error::Dest("managed payload batch is unavailable".into())),
            },
        };
        for i in pending {
            results[i] = Some(rest.clone());
        }
        results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| Err(Error::Dest("managed payload batch lost an item".into())))
            })
            .collect()
    }

    fn read(reply: ureq::Response, limit: u64) -> Result<Vec<u8>, Error> {
        let mut body = Vec::new();
        reply
            .into_reader()
            .take(limit + 1)
            .read_to_end(&mut body)
            .map_err(|_| Error::Dest("managed destination reply failed".into()))?;
        if body.len() as u64 > limit {
            return Err(Error::Dest("managed destination reply too large".into()));
        }
        Ok(body)
    }
}

impl Dest for ManagedDest {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        Self::check(self.request("head", key).call())?
            .map(|reply| {
                serde_json::from_slice(&Self::read(reply, 1024)?)
                    .map_err(|_| Error::Dest("invalid managed payload identity".into()))
            })
            .transpose()
    }

    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        metrics: &Metrics,
    ) -> Result<(), Error> {
        if size > wire::MAX_BLOB {
            return self.put_multipart(key, body, size, &metrics.sha256);
        }
        let mut bytes = Vec::new();
        body.take(size + 1).read_to_end(&mut bytes).map_err(|e| {
            Error::Dest(format!(
                "could not verify managed payload bytes: {}",
                wire::safe_detail(&e.to_string())
            ))
        })?;
        if bytes.len() as u64 != size {
            return Err(Error::Dest(
                "managed payload has an unexpected length".into(),
            ));
        }
        if size <= wire::PUT_MANY_ITEM && self.batching.load(Ordering::SeqCst) {
            let small = Small {
                key: key.to_string(),
                sha256: metrics.sha256.clone(),
                blake3: metrics.blake3.clone(),
                bytes,
            };
            match self
                .batcher
                .put(small.clone(), &|items| self.send_many(items))
            {
                Err(Error::NotBuilt(_)) => bytes = small.bytes,
                done => return done,
            }
        }
        let result = self.send(
            || {
                self.request("put-blob", key)
                    .set(wire::SHA256, &metrics.sha256)
                    .set(wire::BLAKE3, &metrics.blake3)
            },
            &bytes,
        )?;
        let reply = Self::check(result)?
            .ok_or_else(|| Error::Dest("managed payload route is unavailable".into()))?;
        // The write is create-only: `created: false` is the same blob already stored.
        let status = reply.status();
        let receipt: serde_json::Value =
            serde_json::from_slice(&Self::read(reply, 1024)?).unwrap_or_default();
        if status == 200 && receipt["created"] == false {
            return Err(Error::Exists);
        }
        Ok(())
    }

    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        if keys.is_empty() || keys.len() > wire::HEAD_MANY {
            return Err(Error::Dest("invalid managed existence batch".into()));
        }
        let body = serde_json::to_vec(&wire::HeadMany {
            keys: keys.to_vec(),
        })
        .map_err(|_| Error::Dest("invalid managed existence batch".into()))?;
        let reply = Self::check(self.request("head-many", "").send_bytes(&body))?
            .ok_or_else(|| Error::Dest("managed existence batch is unavailable".into()))?;
        let answer: wire::HeadManyReply =
            serde_json::from_slice(&Self::read(reply, wire::HEAD_MANY_REPLY)?)
                .map_err(|_| Error::Dest("invalid managed existence batch reply".into()))?;
        if answer.heads.len() != keys.len() {
            return Err(Error::Dest("invalid managed existence batch reply".into()));
        }
        Ok(answer.heads)
    }

    fn known_sources(
        &self,
        account: &str,
        bucket: &str,
        keys: &[String],
    ) -> Result<Vec<Option<Known>>, Error> {
        if keys.is_empty() || keys.len() > unchanged::MANY {
            return Err(Error::Dest("invalid managed sightings batch".into()));
        }
        let body = serde_json::to_vec(&unchanged::SightingsMany {
            account: account.to_string(),
            bucket: bucket.to_string(),
            keys: keys.to_vec(),
        })
        .map_err(|_| Error::Dest("invalid managed sightings batch".into()))?;
        let reply = Self::check(self.request("sightings-many", "").send_bytes(&body))?
            .ok_or_else(|| Error::Dest("managed sightings batch is unavailable".into()))?;
        let answer: unchanged::SightingsReply =
            serde_json::from_slice(&Self::read(reply, unchanged::MANY_REPLY)?)
                .map_err(|_| Error::Dest("invalid managed sightings reply".into()))?;
        if answer.known.len() != keys.len() {
            return Err(Error::Dest("invalid managed sightings reply".into()));
        }
        Ok(answer.known)
    }

    fn transform_links(
        &self,
        keys: &[String],
    ) -> Result<Vec<Vec<pigeon_ingest::transform_links::Found>>, Error> {
        use pigeon_ingest::transform_links::{LinksMany, LinksReply, MANY, MANY_REPLY};
        if keys.is_empty() || keys.len() > MANY {
            return Err(Error::Dest("invalid managed transform-links batch".into()));
        }
        let body = serde_json::to_vec(&LinksMany {
            keys: keys.to_vec(),
        })
        .map_err(|_| Error::Dest("invalid managed transform-links batch".into()))?;
        let reply = Self::check(self.request("transform-links", "").send_bytes(&body))?
            .ok_or_else(|| Error::Dest("managed transform-links batch is unavailable".into()))?;
        let answer: LinksReply = serde_json::from_slice(&Self::read(reply, MANY_REPLY)?)
            .map_err(|_| Error::Dest("invalid managed transform-links reply".into()))?;
        if answer.found.len() != keys.len() {
            return Err(Error::Dest("invalid managed transform-links reply".into()));
        }
        Ok(answer.found)
    }

    fn parts_in_flight_max(&self) -> u64 {
        self.parts.max()
    }

    fn destination_retries(&self) -> pigeon_ingest::timing::SourceRetries {
        self.retry.stats()
    }

    fn put_object(&self, key: &str, body: &[u8], _content_type: &str) -> Result<(), Error> {
        if body.len() as u64 > wire::MAX_CONTROL {
            return Err(Error::Dest("control object exceeds managed limit".into()));
        }
        Self::check(self.send(|| self.request("put-object", key), body)?)?
            .ok_or_else(|| Error::Dest("managed control route is unavailable".into()))?;
        Ok(())
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        Self::check(self.request("get", key).call())?
            .map(|reply| Self::read(reply, wire::MAX_CONTROL))
            .transpose()
    }
}
