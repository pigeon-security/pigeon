//! The S3 source: lists a bucket and streams its objects. It has no write method.

use std::io::Read;

use pigeon_core::s3::{EMPTY_SHA256, Keys, list_objects_query, object_path, parse_list_objects};
use pigeon_ingest::Error;
use pigeon_ingest::engine::{Object, Page, Source};

use crate::client::{Body, Client};
use crate::source_retry::Retrier;

/// A bucket on an S3-compatible endpoint, read through path-style requests. A throttling or
/// transient answer is tried again before the read fails (see [`crate::source_retry`]).
pub struct S3Source {
    client: Client,
    prefix: String,
    retry: Retrier,
}

impl S3Source {
    /// A source for `bucket` at `endpoint`, listing keys under `prefix` (empty for all).
    pub fn new(endpoint: &str, region: &str, bucket: &str, prefix: &str, keys: Keys) -> Self {
        Self {
            client: Client::new(endpoint, region, bucket, keys),
            prefix: prefix.to_string(),
            retry: Retrier::default(),
        }
    }

    /// The same source, trying reads again per `retry` (tests give it a fake clock).
    pub fn with_retry(mut self, retry: Retrier) -> Self {
        self.retry = retry;
        self
    }

    /// One signed GET of `path`, tried again per the retrier; errors read `what` and the reason.
    fn get(
        &self,
        key: Option<&str>,
        path: &str,
        query: &[(String, String)],
        headers: &[(String, String)],
        what: &str,
    ) -> Result<ureq::Response, Error> {
        self.retry.run(key, || {
            self.client
                .call("GET", path, query, headers, EMPTY_SHA256, Body::Empty)
                .map_err(|f| f.for_source(|text| format!("{what}: {text}")))
        })
    }
}

impl Source for S3Source {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let mut query = list_objects_query(Some(&self.prefix), None, 1000, token);
        if let (Some(a), None) = (after, token) {
            query.push(("start-after".into(), a.into()));
        }
        let path = object_path(&self.client.bucket, "");
        let res = self.get(None, &path, &query, &[], "listing failed")?;
        let xml = res
            .into_string()
            .map_err(|e| Error::Source(format!("the listing could not be read: {e}")))?;
        let listing = parse_list_objects(&xml).map_err(|e| Error::Source(e.to_string()))?;
        Ok(Page {
            objects: listing
                .objects
                .into_iter()
                .map(|o| Object {
                    key: o.key,
                    size: o.size,
                    etag: Some(o.etag).filter(|e| !e.is_empty()),
                    modified: Some(o.last_modified).filter(|m| !m.is_empty()),
                })
                .collect(),
            next: listing.next,
        })
    }

    fn head_object(&self, key: &str) -> Result<Option<Object>, Error> {
        use pigeon_ingest::source_credentials::read_key_refusal;

        if key.is_empty() || !key.starts_with(&self.prefix) || read_key_refusal(key).is_some() {
            return Err(Error::Source(
                "source HEAD key is invalid or outside the prefix".into(),
            ));
        }
        let path = object_path(&self.client.bucket, key);
        let res = self.retry.run(Some(key), || {
            match self
                .client
                .call("HEAD", &path, &[], &[], EMPTY_SHA256, Body::Empty)
            {
                Ok(res) => Ok(Some(res)),
                Err(f) if f.status == Some(404) => Ok(None),
                Err(f) => Err(f.for_source(|_| "source HEAD request failed".into())),
            }
        })?;
        let Some(res) = res else { return Ok(None) };
        if res.status() != 200 {
            return Err(Error::Source("unexpected source HEAD status".into()));
        }
        let size = res
            .header("content-length")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| Error::Source("source HEAD has no valid content length".into()))?;
        let header = |name| {
            res.header(name)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        Ok(Some(Object {
            key: key.into(),
            size,
            etag: header("etag")
                .map(|value| value.trim_matches('"').to_owned())
                .filter(|value| !value.is_empty()),
            modified: header("last-modified"),
        }))
    }

    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        let path = object_path(&self.client.bucket, key);
        let res = self.get(Some(key), &path, &[], &[], &format!("cannot read {key}"))?;
        Ok(Box::new(res.into_reader()))
    }

    /// The object from `offset` on, with a signed `Range`; only a 206 from exactly that byte.
    fn open_at(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>, Error> {
        if offset == 0 {
            return self.open(key);
        }
        let path = object_path(&self.client.bucket, key);
        let range = [("range".to_string(), format!("bytes={offset}-"))];
        let res = self.get(Some(key), &path, &[], &range, &format!("cannot read {key}"))?;
        let start = res
            .header("content-range")
            .and_then(|r| r.strip_prefix("bytes "))
            .and_then(|r| r.split('-').next())
            .and_then(|s| s.trim().parse::<u64>().ok());
        if res.status() != 206 || start != Some(offset) {
            return Err(Error::Source(format!(
                "cannot read {key} from byte {offset}: HTTP {}",
                res.status()
            )));
        }
        Ok(Box::new(res.into_reader()))
    }

    fn source_retries(&self) -> pigeon_ingest::timing::SourceRetries {
        self.retry.stats()
    }
}
