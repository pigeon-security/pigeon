//! Copies immutable versions of Data objects into an independent B2 repository.
use futures_util::StreamExt;
use pigeon_core::s3;
use pigeon_ingest::audit::{FailureCategory, FailureReason};
use pigeon_ingest::backup_upload::{self, Verified};
use pigeon_ingest::datastore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use worker::{
    Conditional, Env, Fetch, Headers, Method, Range, Request, RequestInit, RequestRedirect,
    Response,
};

mod multipart;
pub use multipart::resume;

const PART_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;

#[derive(Deserialize)]
struct Backup {
    endpoint: String,
    region: String,
    bucket: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Copy {
    pub size: u64,
    pub stored: bool,
    pub scheduled: bool,
}

/// Why a backup step failed: the redacted reason its receipt keeps, and a detail for the
/// Worker's log only.
#[derive(Debug)]
pub struct Failure {
    pub reason: FailureReason,
    pub(crate) detail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let category = serde_json::to_value(self.reason.category).unwrap_or_default();
        write!(
            f,
            "{} ({})",
            self.detail,
            category.as_str().unwrap_or("other")
        )
    }
}

/// A Data, D1 or Queue call of the Worker itself.
impl From<worker::Error> for Failure {
    fn from(err: worker::Error) -> Self {
        Self {
            reason: FailureReason::new(FailureCategory::Internal),
            detail: err.to_string(),
        }
    }
}

pub type Outcome<T> = std::result::Result<T, Failure>;

/// `failure` with the request it came from before its detail: the check before a put makes
/// two (the object, then its retention), and the reason alone cannot tell them apart.
pub(crate) fn labelled(request: &str, failure: Failure) -> Failure {
    Failure {
        detail: format!("{request}: {}", failure.detail),
        ..failure
    }
}

pub(crate) fn fail(category: FailureCategory, detail: impl Into<String>) -> Failure {
    Failure {
        reason: FailureReason::new(category),
        detail: detail.into(),
    }
}

fn misconfigured(err: worker::Error) -> Failure {
    Failure {
        reason: FailureReason::new(FailureCategory::Config),
        detail: err.to_string(),
    }
}

pub(crate) fn unavailable(err: worker::Error) -> Failure {
    Failure {
        reason: FailureReason::new(FailureCategory::B2Unavailable),
        detail: err.to_string(),
    }
}

/// The destination of one queue batch, verified at most once (`Verified`).
pub type Batch = Verified<Target>;

/// The verified destination of `batch`, checking it only for the batch's first copy.
async fn target<'a>(env: &Env, batch: &'a mut Batch) -> Outcome<&'a Target> {
    batch
        .get(|| async {
            Target::verified(env).await.map_err(|failure| {
                worker::console_log!("the backup destination failed its checks: {failure}");
                failure.reason
            })
        })
        .await
        .map_err(|reason| Failure {
            reason,
            detail: "the backup destination failed its checks in this batch".into(),
        })
}

pub struct Target {
    endpoint: s3::Endpoint,
    bucket: String,
    keys: s3::Keys,
}

impl Target {
    /// The destination bound to the Worker, unchecked: its checks are the caller's.
    pub(crate) async fn open(env: &Env) -> Outcome<Self> {
        Self::open_bound(env, "BACKUP", "B2_KEYS").await
    }

    /// The Data export's bucket (docs/plans/data-export.md), with its own key, unchecked.
    pub(crate) async fn open_export(env: &Env) -> Outcome<Self> {
        Self::open_bound(
            env,
            pigeon_ingest::export::BINDING,
            pigeon_ingest::export::KEYS_BINDING,
        )
        .await
    }

    /// The Data export's bucket, after the backup's own checks: a key restricted to it with
    /// no delete, bypass or retention change, a private bucket and default Governance
    /// retention.
    pub(crate) async fn verified_export(env: &Env) -> Outcome<Self> {
        let target = Self::open_export(env).await?;
        target.require_restricted_key().await?;
        target.require_private().await?;
        target.require_governance().await?;
        Ok(target)
    }

    async fn open_bound(env: &Env, config_binding: &str, keys_binding: &str) -> Outcome<Self> {
        let config: Backup =
            serde_json::from_str(&env.var(config_binding).map_err(misconfigured)?.to_string())
                .map_err(|_| {
                    fail(
                        FailureCategory::Config,
                        format!("{config_binding} is not set"),
                    )
                })?;
        if config.endpoint.trim_end_matches('/')
            != format!("https://s3.{}.backblazeb2.com", config.region)
            || config.region.is_empty()
            || !config
                .region
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || !(3..=63).contains(&config.bucket.len())
            || !config
                .bucket
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(fail(
                FailureCategory::Config,
                "the backup destination is invalid",
            ));
        }
        let secret = env
            .secret_store(keys_binding)
            .map_err(misconfigured)?
            .get()
            .await
            .map_err(misconfigured)?
            .ok_or_else(|| fail(FailureCategory::Config, "the backup key is not set"))?;
        Ok(Self {
            endpoint: s3::Endpoint {
                base: config.endpoint.trim_end_matches('/').into(),
                region: config.region,
            },
            bucket: config.bucket,
            keys: s3::parse_keys(&secret).map_err(misconfigured)?,
        })
    }

    async fn request(
        &self,
        method: Method,
        key: &str,
        query: &[(String, String)],
        extra: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Outcome<Response> {
        let path = s3::object_path(&self.bucket, key);
        let date = s3::amz_date(worker::js_sys::Date::now());
        let signed = s3::sign(
            method.as_ref(),
            &self.endpoint,
            &path,
            query,
            extra,
            &datastore::sha256_hex(body.unwrap_or_default()),
            &self.keys,
            &date,
        );
        let headers = Headers::new();
        for (k, v) in signed.iter().filter(|(k, _)| k != "host") {
            headers.set(k, v)?;
        }
        let mut req = RequestInit::new();
        req.with_method(method)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        if let Some(body) = body {
            req.with_body(Some(worker::js_sys::Uint8Array::from(body).into()));
        }
        let mut url = format!("{}{path}", self.endpoint.base);
        if !query.is_empty() {
            let mut pairs = query
                .iter()
                .map(|(k, v)| (s3::uri_encode(k, true), s3::uri_encode(v, true)))
                .collect::<Vec<_>>();
            pairs.sort();
            url.push('?');
            url.push_str(
                &pairs
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        Fetch::Request(Request::new_with_init(&url, &req)?)
            .send()
            .await
            .map_err(unavailable)
    }

    /// The backup bucket's name.
    pub(crate) fn bucket(&self) -> &str {
        &self.bucket
    }

    /// `b2_authorize_account` with the key: its answer, for the key's scope and the native
    /// API's address and token. A refusal keeps the native error's `code`.
    pub(crate) async fn authorize(&self) -> Outcome<serde_json::Value> {
        let credentials = format!(
            "{}:{}",
            self.keys.access_key_id, self.keys.secret_access_key
        );
        let headers = Headers::new();
        headers.set(
            "authorization",
            &format!("Basic {}", pigeon_core::git::base64(credentials.as_bytes())),
        )?;
        let mut init = RequestInit::new();
        init.with_method(Method::Get)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let mut res = Fetch::Request(Request::new_with_init(
            "https://api.backblazeb2.com/b2api/v4/b2_authorize_account",
            &init,
        )?)
        .send()
        .await
        .map_err(unavailable)?;
        require_native_ok(&mut res).await?;
        res.json().await.map_err(unavailable)
    }

    /// What the bucket-level checks of a dehydrate verify run read, once per run
    /// (`pigeon_ingest::dehydrate::BucketChecks::of`): the bucket's ACL and Object Lock
    /// configuration, the key's `allowed`, and the bucket's lifecycle rules from
    /// `b2_list_buckets`, which the key's `readBuckets` allows.
    pub(crate) async fn bucket_checks(&self) -> Outcome<pigeon_ingest::dehydrate::BucketChecks> {
        let auth = self.authorize().await?;
        let allowed = auth["apiInfo"]["storageApi"]["allowed"].clone();
        let api = auth["apiInfo"]["storageApi"]["apiUrl"]
            .as_str()
            .filter(|url| url.starts_with("https://") && url.ends_with(".backblazeb2.com"))
            .ok_or_else(|| fail(FailureCategory::B2Refused, "B2 named no API address"))?
            .to_string();
        let token = auth["authorizationToken"].as_str().unwrap_or_default();
        let account = auth["accountId"].as_str().unwrap_or_default();
        let headers = Headers::new();
        headers.set("authorization", token)?;
        headers.set("content-type", "application/json")?;
        let body = serde_json::json!({ "accountId": account, "bucketName": self.bucket });
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(worker::wasm_bindgen::JsValue::from_str(
                &body.to_string(),
            )));
        let mut res = Fetch::Request(Request::new_with_init(
            &format!("{api}/b2api/v4/b2_list_buckets"),
            &init,
        )?)
        .send()
        .await
        .map_err(unavailable)?;
        require_ok(&mut res).await?;
        let listed: serde_json::Value = res.json().await.map_err(unavailable)?;
        let lifecycle = listed["buckets"]
            .as_array()
            .and_then(|b| b.iter().find(|b| b["bucketName"] == self.bucket.as_str()))
            .map(|b| b["lifecycleRules"].clone())
            .unwrap_or(serde_json::Value::Bool(false));
        let mut acl = self
            .request(Method::Get, "", &[("acl".into(), String::new())], &[], None)
            .await?;
        require_ok(&mut acl).await?;
        let acl = acl.text().await.map_err(unavailable)?;
        let mut lock = self
            .request(
                Method::Get,
                "",
                &[("object-lock".into(), String::new())],
                &[],
                None,
            )
            .await?;
        require_ok(&mut lock).await?;
        let lock = lock.text().await.map_err(unavailable)?;
        Ok(pigeon_ingest::dehydrate::BucketChecks::of(
            &acl,
            &lock,
            &allowed,
            &self.bucket,
            &lifecycle,
        ))
    }

    /// A backup object's `HEAD`, by the headers a dehydrate check compares; `None` on 404.
    pub(crate) async fn head(
        &self,
        key: &str,
    ) -> Outcome<Option<pigeon_ingest::dehydrate::B2Head>> {
        let mut res = self.request(Method::Head, key, &[], &[], None).await?;
        if res.status_code() == 404 {
            return Ok(None);
        }
        require_ok(&mut res).await?;
        let h = res.headers();
        Ok(Some(pigeon_ingest::dehydrate::B2Head {
            length: h.get("content-length")?.and_then(|n| n.parse::<u64>().ok()),
            sha256: h.get("x-amz-meta-sha256")?,
            r2_key: h.get("x-amz-meta-pigeon-r2-key")?,
            lock_mode: h.get("x-amz-object-lock-mode")?,
            retain_until: h.get("x-amz-object-lock-retain-until-date")?,
        }))
    }

    /// Uploads a dehydrate manifest file (a part or the index) under the bucket's default
    /// Object Lock, like any backup object: private, encrypted, with its `content-md5`.
    pub(crate) async fn put_manifest(
        &self,
        key: &str,
        body: &[u8],
        content_type: &str,
    ) -> Outcome<()> {
        let mut headers = vec![
            ("content-type".to_string(), content_type.to_string()),
            ("x-amz-acl".to_string(), "private".to_string()),
            (
                "x-amz-server-side-encryption".to_string(),
                "AES256".to_string(),
            ),
            ("x-amz-meta-sha256".to_string(), datastore::sha256_hex(body)),
        ];
        headers.extend(backup_upload::part_headers(body));
        let mut res = self
            .request(Method::Put, key, &[], &headers, Some(body))
            .await?;
        require_ok(&mut res).await
    }

    async fn require_restricted_key(&self) -> Outcome<()> {
        let credentials = format!(
            "{}:{}",
            self.keys.access_key_id, self.keys.secret_access_key
        );
        let headers = Headers::new();
        headers.set(
            "authorization",
            &format!("Basic {}", pigeon_core::git::base64(credentials.as_bytes())),
        )?;
        let mut init = RequestInit::new();
        init.with_method(Method::Get)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let mut res = Fetch::Request(Request::new_with_init(
            "https://api.backblazeb2.com/b2api/v4/b2_authorize_account",
            &init,
        )?)
        .send()
        .await
        .map_err(unavailable)?;
        require_ok(&mut res).await?;
        let result: serde_json::Value = res.json().await.map_err(unavailable)?;
        let access = &result["apiInfo"]["storageApi"];
        if access["s3ApiUrl"].as_str() != Some(self.endpoint.base.as_str())
            || !datastore::backup_key_scope(&access["allowed"], &self.bucket)
        {
            return Err(fail(
                FailureCategory::Config,
                "the B2 backup credential must have only the approved bucket and backup permissions",
            ));
        }
        Ok(())
    }

    async fn require_private(&self) -> Outcome<()> {
        let mut res = self
            .request(Method::Get, "", &[("acl".into(), String::new())], &[], None)
            .await?;
        require_ok(&mut res).await?;
        if !datastore::backup_is_private(&res.text().await.map_err(unavailable)?) {
            return Err(fail(
                FailureCategory::Config,
                "the B2 backup bucket is not private",
            ));
        }
        Ok(())
    }

    async fn require_governance(&self) -> Outcome<()> {
        let mut res = self
            .request(
                Method::Get,
                "",
                &[("object-lock".into(), String::new())],
                &[],
                None,
            )
            .await?;
        require_ok(&mut res).await?;
        if !datastore::backup_governance(&res.text().await.map_err(unavailable)?) {
            return Err(fail(
                FailureCategory::Config,
                "the backup bucket must have default Governance Object Lock retention",
            ));
        }
        Ok(())
    }

    pub(crate) async fn exists(&self, key: &str, sha: &str, size: u64) -> Outcome<bool> {
        let mut res = self.request(Method::Head, key, &[], &[], None).await?;
        if res.status_code() == 404 {
            return Ok(false);
        }
        require_ok(&mut res).await?;
        let headers = res.headers();
        let checksum = headers.get("x-amz-meta-sha256")?;
        let length = headers
            .get("content-length")?
            .and_then(|n| n.parse::<u64>().ok());
        if checksum.as_deref() != Some(sha) || length != Some(size) {
            return Err(fail(
                FailureCategory::ExistingDiffers,
                "an existing backup at this object key has a different checksum or size",
            ));
        }
        self.require_retention(key).await?;
        Ok(true)
    }

    /// The Data export's check of an object, as [`Target::exists`] but by a `GET` of its first
    /// byte (`Range: bytes=0-0`) instead of a `HEAD`, so a refusal carries B2's error `<Code>`
    /// (a `HEAD` answer has no body). 404 is not there; else its `x-amz-meta-sha256` and its
    /// size (the `Content-Range` total) must match, and it must hold an active retention. An
    /// empty object has no first byte: on 416 it is read whole, which is nothing.
    pub(crate) async fn export_exists(&self, key: &str, sha: &str, size: u64) -> Outcome<bool> {
        let range = [("range".to_string(), "bytes=0-0".to_string())];
        let mut res = self.request(Method::Get, key, &[], &range, None).await?;
        if res.status_code() == 416 {
            res = self.request(Method::Get, key, &[], &[], None).await?;
        }
        let status = res.status_code();
        if status == 404 {
            return Ok(false);
        }
        require_ok(&mut res)
            .await
            .map_err(|f| labelled("object GET", f))?;
        let headers = res.headers();
        let checksum = headers.get("x-amz-meta-sha256")?;
        let length = pigeon_ingest::export::native::ranged_size(
            status,
            headers.get("content-range")?.as_deref(),
            headers
                .get("content-length")?
                .and_then(|n| n.parse::<u64>().ok()),
        );
        let Some(length) = length else {
            return Err(Failure {
                reason: FailureReason {
                    category: FailureCategory::B2Refused,
                    status: Some(status),
                    code: None,
                },
                detail: "B2 gave no size for the exported object".into(),
            });
        };
        if checksum.as_deref() != Some(sha) || length != size {
            return Err(fail(
                FailureCategory::ExistingDiffers,
                "an existing export at this object key has a different checksum or size",
            ));
        }
        self.require_retention(key)
            .await
            .map_err(|f| labelled("retention GET", f))?;
        Ok(true)
    }

    /// An active retention lock on the object at `key`, by `GET ?retention`.
    async fn require_retention(&self, key: &str) -> Outcome<()> {
        let mut retention = self
            .request(
                Method::Get,
                key,
                &[("retention".into(), String::new())],
                &[],
                None,
            )
            .await?;
        require_ok(&mut retention).await?;
        let retention = retention.text().await.map_err(unavailable)?;
        if !datastore::backup_retention(&retention)
            .is_some_and(|date| worker::js_sys::Date::parse(date) > worker::js_sys::Date::now())
        {
            return Err(fail(
                FailureCategory::NoRetention,
                "the backup object has no active retention lock",
            ));
        }
        Ok(())
    }

    async fn verified(env: &Env) -> Outcome<Self> {
        let target = Self::open(env).await?;
        target.require_restricted_key().await?;
        target.require_private().await?;
        target.require_governance().await?;
        Ok(target)
    }

    async fn write(&self, source: &Source<'_>, key: &str, sha: &str) -> Outcome<()> {
        if source.size <= PART_BYTES {
            let bytes = source.read(0, source.size).await?;
            if datastore::sha256_hex(&bytes) != sha {
                return Err(fail(
                    FailureCategory::SourceChanged,
                    "the Data object changed while copying",
                ));
            }
            // The bucket's Object Lock needs an integrity header: `content-md5`, signed.
            let mut res = self
                .request(
                    Method::Put,
                    key,
                    &[],
                    &backup_upload::put_headers(source.key, sha, &bytes),
                    Some(&bytes),
                )
                .await?;
            return require_ok(&mut res).await;
        }
        let id = self.begin_multipart(source.key, key, sha).await?;
        let copied = self.write_parts(source, key, sha, &id).await;
        if copied.is_err() {
            let _ = self.abort_multipart(key, &id).await;
        }
        copied
    }

    async fn begin_multipart(&self, source: &str, key: &str, sha: &str) -> Outcome<String> {
        let mut res = self
            .request(
                Method::Post,
                key,
                &[("uploads".into(), String::new())],
                &backup_upload::metadata(source, sha),
                None,
            )
            .await?;
        require_ok(&mut res).await?;
        let xml = res.text().await.map_err(unavailable)?;
        object_id(&xml).map(str::to_string).ok_or_else(|| {
            fail(
                FailureCategory::B2Refused,
                "B2 did not return a multipart upload ID",
            )
        })
    }

    pub(crate) async fn put_part(
        &self,
        key: &str,
        id: &str,
        number: usize,
        bytes: &[u8],
    ) -> Outcome<String> {
        let query = [
            ("partNumber".into(), number.to_string()),
            ("uploadId".into(), id.into()),
        ];
        let mut res = self
            .request(
                Method::Put,
                key,
                &query,
                &backup_upload::part_headers(bytes),
                Some(bytes),
            )
            .await?;
        require_ok(&mut res).await?;
        res.headers()
            .get("etag")?
            .map(|v| v.trim_matches('"').to_string())
            .filter(|etag| valid_part_etag(etag))
            .ok_or_else(|| {
                fail(
                    FailureCategory::B2Refused,
                    "B2 did not return a multipart ETag",
                )
            })
    }

    pub(crate) async fn complete_multipart(
        &self,
        key: &str,
        id: &str,
        parts: &[String],
    ) -> Outcome<()> {
        let mut manifest = String::from(
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        for (i, etag) in parts.iter().enumerate() {
            if !valid_part_etag(etag) {
                return Err(fail(
                    FailureCategory::Internal,
                    "invalid saved backup multipart ETag",
                ));
            }
            let number = i + 1;
            manifest.push_str(&format!(
                "<Part><ETag>{etag}</ETag><PartNumber>{number}</PartNumber></Part>"
            ));
        }
        manifest.push_str("</CompleteMultipartUpload>");
        let mut res = self
            .request(
                Method::Post,
                key,
                &[("uploadId".into(), id.into())],
                &[("content-type".into(), "application/xml".into())],
                Some(manifest.as_bytes()),
            )
            .await?;
        require_ok(&mut res).await?;
        if !res
            .text()
            .await
            .map_err(unavailable)?
            .contains("<CompleteMultipartUploadResult")
        {
            return Err(fail(
                FailureCategory::B2Refused,
                "B2 did not confirm multipart completion",
            ));
        }
        Ok(())
    }

    pub(crate) async fn abort_multipart(&self, key: &str, id: &str) -> Outcome<()> {
        // This only cancels an incomplete upload. A completed backup key is never deleted.
        let mut res = self
            .request(
                Method::Delete,
                key,
                &[("uploadId".into(), id.into())],
                &[],
                None,
            )
            .await?;
        if res.status_code() == 404 {
            Ok(())
        } else {
            require_ok(&mut res).await
        }
    }

    /// A single `PUT` of `body` at `key` with `headers` and its `content-md5`.
    pub(crate) async fn put_with(
        &self,
        key: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Outcome<()> {
        let mut all = headers.to_vec();
        all.extend(backup_upload::part_headers(body));
        let mut res = self
            .request(Method::Put, key, &[], &all, Some(body))
            .await?;
        require_ok(&mut res).await
    }

    /// Starts a multipart upload at `key` with `headers`: its upload ID.
    pub(crate) async fn begin_with(
        &self,
        key: &str,
        headers: &[(String, String)],
    ) -> Outcome<String> {
        let mut res = self
            .request(
                Method::Post,
                key,
                &[("uploads".into(), String::new())],
                headers,
                None,
            )
            .await?;
        require_ok(&mut res).await?;
        let xml = res.text().await.map_err(unavailable)?;
        object_id(&xml).map(str::to_string).ok_or_else(|| {
            fail(
                FailureCategory::B2Refused,
                "B2 did not return a multipart upload ID",
            )
        })
    }

    /// `length` bytes of the object at `key` from `offset`; `None` when there is no object.
    pub(crate) async fn get_range(
        &self,
        key: &str,
        offset: u64,
        length: u64,
    ) -> Outcome<Option<Vec<u8>>> {
        let range = format!("bytes={offset}-{}", offset + length.max(1) - 1);
        let mut res = self
            .request(Method::Get, key, &[], &[("range".into(), range)], None)
            .await?;
        if res.status_code() == 404 {
            return Ok(None);
        }
        require_ok(&mut res).await?;
        let bytes = res.bytes().await.map_err(unavailable)?;
        if bytes.len() as u64 != length {
            return Err(fail(
                FailureCategory::B2Refused,
                "B2 returned an unexpected range size",
            ));
        }
        Ok(Some(bytes))
    }

    async fn write_parts(
        &self,
        source: &Source<'_>,
        key: &str,
        sha: &str,
        id: &str,
    ) -> Outcome<()> {
        let mut parts = Vec::new();
        let mut digest = Sha256::new();
        for (i, start) in (0..source.size).step_by(PART_BYTES as usize).enumerate() {
            let bytes = source
                .read(start, (source.size - start).min(PART_BYTES))
                .await?;
            digest.update(&bytes);
            parts.push(self.put_part(key, id, i + 1, &bytes).await?);
        }
        if format!("{:x}", digest.finalize()) != sha {
            return Err(fail(
                FailureCategory::SourceChanged,
                "the Data object changed while copying",
            ));
        }
        self.complete_multipart(key, id, &parts).await
    }
}

fn valid_part_etag(etag: &str) -> bool {
    etag.len() == 32 && etag.bytes().all(|c| c.is_ascii_hexdigit())
}

/// A 2xx, or the redacted reason: the status and the error body's `<Code>`, never its
/// `<Message>`.
pub(crate) async fn require_ok(response: &mut Response) -> Outcome<()> {
    let status = response.status_code();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    Err(Failure {
        reason: backup_upload::b2_failure(status, &body),
        detail: refused_detail(
            format!("B2 refused the backup request ({status})"),
            backup_upload::error_message(&body),
        ),
    })
}

/// A 2xx from B2's native API, or the redacted reason: the status and the JSON error's
/// `code`, never its `message`.
pub(crate) async fn require_native_ok(response: &mut Response) -> Outcome<()> {
    let status = response.status_code();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    Err(Failure {
        reason: pigeon_ingest::export::native::native_failure(status, &body),
        detail: refused_detail(
            format!("B2 refused the native request ({status})"),
            pigeon_ingest::export::native::native_message(&body),
        ),
    })
}

/// A refusal's log detail with B2's own message after it, cut short. The detail stays out of
/// receipts; the export redacts it before its report shows it.
fn refused_detail(what: String, message: Option<String>) -> String {
    match message {
        Some(message) => {
            let message: String = message.chars().take(300).collect();
            format!("{what}: {message}")
        }
        None => what,
    }
}

pub(crate) fn object_id(xml: &str) -> Option<&str> {
    let id = xml.split_once("<UploadId>")?.1.split_once("</UploadId>")?.0;
    (!id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=')))
    .then_some(id)
}

struct Source<'a> {
    bucket: worker::Bucket,
    key: &'a str,
    etag: String,
    size: u64,
}

impl Source<'_> {
    async fn read(&self, offset: u64, length: u64) -> Outcome<Vec<u8>> {
        let mut get = self.bucket.get(self.key).only_if(Conditional {
            etag_matches: Some(self.etag.clone()),
            ..Default::default()
        });
        if length > 0 {
            get = get.range(Range::OffsetWithLength { offset, length });
        }
        let object = get.execute().await?.ok_or_else(|| {
            fail(
                FailureCategory::SourceChanged,
                "the Data object disappeared while copying",
            )
        })?;
        let bytes = object
            .body()
            .ok_or_else(|| {
                fail(
                    FailureCategory::SourceChanged,
                    "the Data object changed while copying",
                )
            })?
            .bytes()
            .await?;
        if bytes.len() as u64 != length {
            return Err(fail(
                FailureCategory::SourceChanged,
                "the Data object returned an unexpected part size",
            ));
        }
        Ok(bytes)
    }
}

/// Returns None for an object already removed from Data. There is no delete on the B2 side.
/// The destination is verified once for `batch`, by its first copy that reaches B2.
pub async fn copy(
    env: &Env,
    batch: &mut Batch,
    key: &str,
    etag: Option<&str>,
    started_ms: u64,
) -> Outcome<Option<Copy>> {
    if key.is_empty() || key.len() > 1024 {
        return Err(fail(
            FailureCategory::Unsupported,
            "the Data object key cannot be preserved in backup metadata",
        ));
    }
    // The multipart canary and its result are disposable checks, never Data.
    if key.starts_with(pigeon_ingest::immutable_multipart::CANARY_PREFIX)
        || key.starts_with(crate::mail_large::STAGING_PREFIX)
    {
        return Ok(None);
    }
    if env.var("BACKUP_AUDIT_REQUIRED").is_ok() {
        env.bucket("JOBS_AUDIT").map_err(misconfigured)?;
    }
    let bucket = env.bucket("DATA").map_err(misconfigured)?;
    let Some(object) = bucket.head(key).await? else {
        return Ok(None);
    };
    if etag.is_some_and(|etag| object.etag() != etag) {
        // The normal R2 notification carries any replacement. Avoid copying older inventory
        // work against a different object version.
        return Ok(None);
    }
    let source = Source {
        bucket,
        key,
        size: object.size(),
        etag: object.etag(),
    };
    if source.size.div_ceil(PART_BYTES) > MAX_PARTS {
        return Err(fail(
            FailureCategory::Unsupported,
            "the Data object exceeds the backup multipart limit",
        ));
    }

    if source.size > PART_BYTES
        && let Ok(generation) = env.var("BACKUP_GENERATION")
    {
        multipart::enqueue(env, generation.to_string(), &source, started_ms).await?;
        return Ok(Some(Copy {
            size: source.size,
            stored: false,
            scheduled: true,
        }));
    }

    let object = source
        .bucket
        .get(source.key)
        .only_if(Conditional {
            etag_matches: Some(source.etag.clone()),
            ..Default::default()
        })
        .execute()
        .await?
        .ok_or_else(|| {
            fail(
                FailureCategory::SourceChanged,
                "the Data object disappeared before hashing",
            )
        })?;
    let target = target(env, batch).await?;
    let mut digest = Sha256::new();
    let mut read = 0;
    let mut body = object
        .body()
        .ok_or_else(|| {
            fail(
                FailureCategory::SourceChanged,
                "the Data object has no body",
            )
        })?
        .stream()?;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        read += chunk.len() as u64;
        digest.update(&chunk);
    }
    if read != source.size {
        return Err(fail(
            FailureCategory::SourceChanged,
            "the Data object size changed while hashing",
        ));
    }
    let sha = format!("{:x}", digest.finalize());
    if key.starts_with("blobs/sha256/") && key != pigeon_ingest::blob_key(&sha) {
        return Err(fail(
            FailureCategory::ChecksumMismatch,
            "the Data blob does not match the checksum in its key",
        ));
    }

    let destination = datastore::backup_object_key(source.key, &sha);
    if target.exists(&destination, &sha, source.size).await? {
        return Ok(Some(Copy {
            size: source.size,
            stored: false,
            scheduled: false,
        }));
    }
    target.write(&source, &destination, &sha).await?;
    if !target.exists(&destination, &sha, source.size).await? {
        return Err(fail(
            FailureCategory::B2Refused,
            "B2 did not confirm the protected backup object",
        ));
    }
    Ok(Some(Copy {
        size: source.size,
        stored: true,
        scheduled: false,
    }))
}

/// Export one redacted terminal receipt for an R2 create event, without exposing object keys.
pub async fn audit(
    env: &Env,
    event: &str,
    started_ms: u64,
    result: &Outcome<Option<Copy>>,
) -> worker::Result<()> {
    audit_at(
        env,
        event,
        started_ms,
        (worker::js_sys::Date::now() as u64).max(started_ms),
        None,
        result,
    )
    .await
}

async fn audit_at(
    env: &Env,
    event: &str,
    started_ms: u64,
    finished_ms: u64,
    cleanup: Option<pigeon_ingest::audit::Cleanup>,
    result: &Outcome<Option<Copy>>,
) -> worker::Result<()> {
    use pigeon_ingest::audit::{PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal};

    let Ok(bucket) = env.bucket("JOBS_AUDIT") else {
        // Existing home backups do not support instance Jobs.
        return Ok(());
    };
    let instance = env.var("INSTANCE")?.to_string();
    let mut counts = PipelineCounts {
        examined: 1,
        ..Default::default()
    };
    let outcome = match result {
        Ok(Some(copy)) => {
            counts.bytes_read = copy.size;
            if copy.stored {
                counts.stored = 1;
                counts.bytes_written = copy.size;
            } else {
                counts.duplicates = 1;
            }
            PipelineOutcome::Succeeded
        }
        // Gone, replaced or excluded before its copy: nothing to copy, and not a failure.
        // `data_backup_status` counts it as missing.
        Ok(None) => PipelineOutcome::Succeeded,
        Err(_) => {
            counts.failed = 1;
            PipelineOutcome::Failed
        }
    };
    // The redacted reason only: a category, a status and B2's error code.
    let reason = result.as_ref().err().map(|failure| failure.reason.clone());
    let terminal = PipelineTerminal {
        run_id: datastore::sha256_hex(event.as_bytes()),
        started_ms,
        finished_ms: finished_ms.max(started_ms),
        outcome,
        cleanup,
        counts,
        estimated_usd_micros: None,
        reason,
    };
    let record =
        pigeon_ingest::audit::terminal_object(&instance, PipelineKind::BackblazeBackup, &terminal)
            .ok_or_else(|| {
                worker::Error::RustError("the backup audit receipt is invalid".into())
            })?;
    bucket
        .put(&record.key, record.json)
        .http_metadata(worker::HttpMetadata {
            content_type: Some("application/json".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    Ok(())
}

/// Fan out one inventory page and its continuation only after R2 lists it successfully.
pub async fn scan(env: &Env, generation: &str, cursor: Option<String>) -> worker::Result<()> {
    use pigeon_ingest::backup_inventory;
    let bucket = env.bucket("DATA")?;
    let mut list = bucket.list().limit(backup_inventory::PAGE_SIZE);
    if let Some(cursor) = &cursor {
        list = list.cursor(cursor);
    }
    let listed = list.execute().await?;
    let next = if listed.truncated() {
        Some(listed.cursor().ok_or_else(|| {
            worker::Error::RustError("R2 omitted the backup inventory continuation".into())
        })?)
    } else {
        None
    };
    let entries = listed
        .objects()
        .into_iter()
        .map(|o| (o.key(), o.etag()))
        .collect();
    let has_next = next.is_some();
    let messages = backup_inventory::next(generation, cursor.as_deref(), entries, next)
        .ok_or_else(|| {
            worker::Error::RustError("R2 returned an invalid backup inventory page".into())
        })?;
    if !messages.is_empty() {
        env.queue("BACKUP_QUEUE")?.send_batch(messages).await?;
    }
    // Progress for `data_backup_status`, where a Jobs audit bucket is bound. The page is
    // already enqueued, so a failed write is logged, not retried.
    if let Err(err) = progress(env, generation, has_next).await {
        worker::console_log!("could not store backup inventory progress: {err}");
    }
    Ok(())
}

async fn progress(env: &Env, generation: &str, has_next: bool) -> worker::Result<()> {
    use pigeon_ingest::backup_inventory::{Progress, progress_key};
    let Ok(bucket) = env.bucket("JOBS_AUDIT") else {
        return Ok(());
    };
    let instance = env.var("INSTANCE")?.to_string();
    let body = Progress::after_page(generation, has_next, worker::js_sys::Date::now() as u64);
    bucket
        .put(
            progress_key(&instance, generation),
            serde_json::to_string(&body).map_err(|e| worker::Error::RustError(e.to_string()))?,
        )
        .http_metadata(worker::HttpMetadata {
            content_type: Some("application/json".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    Ok(())
}
