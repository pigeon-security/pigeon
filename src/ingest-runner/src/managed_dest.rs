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

/// Waits before a payload write is sent again after the Data Worker answered 5xx or the request
/// failed in transit: about half a minute in all, so a burst of D1 or Worker errors under load
/// does not fail the file (docs/plans/ingest-retry.md; 306 files of a willowgraysen run failed
/// with HTTP 500 in two bursts).
const PUT_PAUSES_MS: [u64; 5] = [500, 1_500, 4_000, 8_000, 15_000];

/// Whether a reply or failure is worth sending the same payload write again for.
fn transient(result: &Result<ureq::Response, ureq::Error>) -> bool {
    matches!(
        result,
        Err(ureq::Error::Status(500 | 502 | 503 | 504, _)) | Err(ureq::Error::Transport(_))
    )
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
        // transit is a burst of D1, R2 or Worker errors, waited out as a single write does
        // ([`PUT_PAUSES_MS`], about half a minute). Every multipart request is idempotent.
        let mut conflicts = 0;
        let mut pauses = PUT_PAUSES_MS.iter();
        let mut starting = STARTING_PAUSES_MS.iter();
        loop {
            let mut request = self.request(op, key).set(wire::SHA256, sha);
            if let Some((name, value)) = field {
                request = request.set(name, value);
            }
            if let Some(prefix) = prefix {
                request = request.set(PREFIX_HEADER, prefix);
            }
            let failure = match request.send_bytes(bytes) {
                Ok(response) if response.status() == 200 => {
                    let malformed = || Error::Dest("invalid managed multipart receipt".into());
                    let receipt: serde_json::Value =
                        serde_json::from_slice(&Self::read(response, 1024)?)
                            .map_err(|_| malformed())?;
                    if !receipt["state"].is_string() {
                        return Err(malformed());
                    }
                    return Ok(receipt);
                }
                Ok(response) => format!("answered HTTP {}", response.status()),
                Err(ureq::Error::Status(409, reply)) => {
                    let mut body = Vec::new();
                    let _ = reply.into_reader().take(4096).read_to_end(&mut body);
                    // Another initiation of the same slot (often this start's own earlier try,
                    // timed out) holds it: the Worker reclaims it after its lease, so wait that
                    // out ([`STARTING_PAUSES_MS`]) rather than fail the file.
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
                    format!("refused {}", wire::refusal(409, &body))
                }
                Err(ureq::Error::Status(status @ 500..=504, reply)) => {
                    let why = Self::refused(status, reply);
                    match pauses.next() {
                        Some(pause) => {
                            std::thread::sleep(Duration::from_millis(*pause));
                            continue;
                        }
                        None => format!("refused {why}"),
                    }
                }
                Err(ureq::Error::Status(status, reply)) => {
                    format!("refused {}", Self::refused(status, reply))
                }
                Err(ureq::Error::Transport(t)) => match pauses.next() {
                    Some(pause) => {
                        std::thread::sleep(Duration::from_millis(*pause));
                        continue;
                    }
                    None => format!("request failed: {}", t.kind()),
                },
            };
            return Err(Error::Dest(format!("managed {op} {failure}")));
        }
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
        self.stage_request("multipart-complete", key, sha, None, &[])?;
        Ok(())
    }

    /// One `put-many` request for `items`, tried again as a single write is after a 5xx or a
    /// failure in transit (each write is create-only, so sending one twice is safe). Answers
    /// each item's result; [`Error::NotBuilt`] for all of them when this Data Worker does not
    /// know `put-many` (an older one), after which every write goes alone.
    fn send_many(&self, items: &[Small]) -> Vec<Result<(), Error>> {
        let all = |e: Error| vec![Err(e); items.len()];
        let framed: Vec<(wire::PutItem, &[u8])> = items
            .iter()
            .map(|s| {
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
        let mut pauses = PUT_PAUSES_MS.iter();
        let result = loop {
            let result = self.request("put-many", "").send_bytes(&body);
            match pauses.next() {
                Some(pause) if transient(&result) => {
                    std::thread::sleep(Duration::from_millis(*pause))
                }
                _ => break result,
            }
        };
        match result {
            Ok(reply) if reply.status() == 200 => {
                let answer = Self::read(reply, wire::PUT_MANY_REPLY)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<wire::PutManyReply>(&b).ok());
                match answer {
                    Some(answer) if answer.results.len() == items.len() => answer
                        .results
                        .iter()
                        .map(wire::PutResult::outcome)
                        .collect(),
                    _ => all(Error::Dest("invalid managed payload batch reply".into())),
                }
            }
            // An older Data Worker refuses the operation it does not know.
            Err(ureq::Error::Status(400 | 403 | 404 | 413, _)) => {
                self.batching.store(false, Ordering::SeqCst);
                all(Error::NotBuilt("put-many"))
            }
            other => match Self::check(other) {
                Err(e) => all(e),
                Ok(_) => all(Error::Dest("managed payload batch is unavailable".into())),
            },
        }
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
        let mut pauses = PUT_PAUSES_MS.iter();
        let result = loop {
            let result = self
                .request("put-blob", key)
                .set(wire::SHA256, &metrics.sha256)
                .set(wire::BLAKE3, &metrics.blake3)
                .send_bytes(&bytes);
            match pauses.next() {
                Some(pause) if transient(&result) => {
                    std::thread::sleep(Duration::from_millis(*pause))
                }
                _ => break result,
            }
        };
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

    fn put_object(&self, key: &str, body: &[u8], _content_type: &str) -> Result<(), Error> {
        if body.len() as u64 > wire::MAX_CONTROL {
            return Err(Error::Dest("control object exceeds managed limit".into()));
        }
        Self::check(self.request("put-object", key).send_bytes(body))?
            .ok_or_else(|| Error::Dest("managed control route is unavailable".into()))?;
        Ok(())
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        Self::check(self.request("get", key).call())?
            .map(|reply| Self::read(reply, wire::MAX_CONTROL))
            .transpose()
    }
}
