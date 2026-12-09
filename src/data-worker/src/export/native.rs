//! The Data export's fallback to B2's own (native) API (docs/plans/data-export.md, "When S3
//! refuses a file"), with the export's own key: its S3 access key ID is the B2 key ID and its
//! secret the application key, so [`Target::authorize`] signs it in. One [`Native`] serves a
//! copy page (or a large copy's delivery): one authorization and one upload URL for all its
//! files. Errors carry the native JSON's status and `code`, never its `message`.

use pigeon_ingest::audit::FailureCategory;
use pigeon_ingest::export::native as pure;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use worker::{Fetch, Headers, Method, Request, RequestInit, RequestRedirect};

use crate::backup::{Outcome, Target, fail, require_native_ok, unavailable};

/// An upload URL and its token, from `b2_get_upload_url` or `b2_get_upload_part_url`.
struct Upload {
    url: String,
    token: String,
}

pub(crate) struct Native {
    api: String,
    token: String,
    bucket_id: String,
    upload: Option<Upload>,
    part_upload: Option<(String, Upload)>,
}

fn now_ms() -> u64 {
    worker::js_sys::Date::now() as u64
}

/// The SHA-1 of `bytes`, lowercase hex, as `X-Bz-Content-Sha1` takes it.
pub(crate) fn sha1_hex(bytes: &[u8]) -> String {
    Sha1::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn post(
    url: &str,
    token: &str,
    extra: &[(String, String)],
    body: Body<'_>,
) -> Outcome<Value> {
    let headers = Headers::new();
    headers.set("authorization", token)?;
    for (name, value) in extra {
        headers.set(name, value)?;
    }
    let body = match body {
        Body::Json(value) => {
            headers.set("content-type", "application/json")?;
            worker::wasm_bindgen::JsValue::from_str(&value.to_string())
        }
        Body::Bytes(bytes) => worker::js_sys::Uint8Array::from(bytes).into(),
    };
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_redirect(RequestRedirect::Manual)
        .with_body(Some(body));
    let mut res = Fetch::Request(Request::new_with_init(url, &init)?)
        .send()
        .await
        .map_err(unavailable)?;
    require_native_ok(&mut res).await?;
    res.json().await.map_err(unavailable)
}

enum Body<'a> {
    Json(Value),
    Bytes(&'a [u8]),
}

fn refused(detail: &str) -> crate::backup::Failure {
    fail(FailureCategory::B2Refused, detail)
}

impl Native {
    /// Authorizes the export's key and finds its bucket's ID: from the key's own scope, else
    /// by `b2_list_buckets` with the bucket's name.
    pub(crate) async fn open(target: &Target) -> Outcome<Self> {
        let auth = target.authorize().await?;
        let api = auth["apiInfo"]["storageApi"]["apiUrl"]
            .as_str()
            .filter(|url| pure::b2_url(url))
            .ok_or_else(|| refused("B2 named no API address"))?
            .to_string();
        let token = auth["authorizationToken"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| refused("B2 gave no authorization token"))?
            .to_string();
        let bucket_id = match pure::authorized_bucket_id(&auth, target.bucket()) {
            Some(id) => id,
            None => {
                let listed = post(
                    &format!("{api}/b2api/v4/b2_list_buckets"),
                    &token,
                    &[],
                    Body::Json(json!({
                        "accountId": auth["accountId"],
                        "bucketName": target.bucket(),
                    })),
                )
                .await?;
                pure::listed_bucket_id(&listed, target.bucket())
                    .ok_or_else(|| refused("B2 did not list the export bucket"))?
            }
        };
        Ok(Self {
            api,
            token,
            bucket_id,
            upload: None,
            part_upload: None,
        })
    }

    async fn call(&self, op: &str, body: Value) -> Outcome<Value> {
        post(
            &format!("{}/b2api/v4/{op}", self.api),
            &self.token,
            &[],
            Body::Json(body),
        )
        .await
    }

    /// The file named exactly `path`, by `b2_list_file_names` from it, one file; its
    /// retention by `b2_get_file_info` when the list answer does not carry it.
    async fn find(&self, path: &str) -> Outcome<Option<Value>> {
        let listed = self
            .call(
                "b2_list_file_names",
                json!({
                    "bucketId": self.bucket_id,
                    "startFileName": path,
                    "prefix": path,
                    "maxFileCount": 1,
                }),
            )
            .await?;
        let Some(file) = pure::listed_file(&listed, path) else {
            return Ok(None);
        };
        if pure::has_retention(file) {
            return Ok(Some(file.clone()));
        }
        let id = file["fileId"]
            .as_str()
            .ok_or_else(|| refused("B2 listed a file without its ID"))?;
        self.call("b2_get_file_info", json!({ "fileId": id }))
            .await
            .map(Some)
    }

    /// Whether `path` is there, the same object (size and SHA-256 info) under an active
    /// Governance retention; a different or unlocked file is the same failure the S3 check
    /// gives.
    pub(crate) async fn exists(&self, path: &str, sha: &str, size: u64) -> Outcome<bool> {
        let Some(file) = self.find(path).await? else {
            return Ok(false);
        };
        pure::check_file(&file, sha, size, now_ms())
            .map(|()| true)
            .map_err(|category| {
                fail(
                    category,
                    "the exported file differs or holds no active retention",
                )
            })
    }

    /// A single `b2_upload_file` of `bytes` at `path` with the S3 put's `headers`, through
    /// this page's upload URL; a failed upload drops the URL, so the next file asks anew.
    pub(crate) async fn upload(
        &mut self,
        path: &str,
        headers: &[(String, String)],
        bytes: &[u8],
    ) -> Outcome<()> {
        if self.upload.is_none() {
            let answer = self
                .call("b2_get_upload_url", json!({ "bucketId": self.bucket_id }))
                .await?;
            self.upload = Some(upload_of(&answer)?);
        }
        let Some(upload) = &self.upload else {
            return Err(refused("no upload URL"));
        };
        let extra = pure::upload_headers(path, headers, &sha1_hex(bytes));
        let done = post(&upload.url, &upload.token, &extra, Body::Bytes(bytes)).await;
        if done.is_err() {
            self.upload = None;
        }
        done.map(|_| ())
    }

    /// `b2_start_large_file` at `path` with the S3 put's `headers`: its file ID.
    pub(crate) async fn start_large(
        &self,
        path: &str,
        headers: &[(String, String)],
    ) -> Outcome<String> {
        let answer = self
            .call(
                "b2_start_large_file",
                pure::start_large_body(&self.bucket_id, path, headers),
            )
            .await?;
        answer["fileId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| refused("B2 did not return a large file ID"))
    }

    /// One `b2_upload_part` (numbered from 1) of the large file `file_id`: its SHA-1.
    pub(crate) async fn upload_part(
        &mut self,
        file_id: &str,
        number: usize,
        bytes: &[u8],
    ) -> Outcome<String> {
        if self
            .part_upload
            .as_ref()
            .is_none_or(|(id, _)| id != file_id)
        {
            let answer = self
                .call("b2_get_upload_part_url", json!({ "fileId": file_id }))
                .await?;
            self.part_upload = Some((file_id.to_string(), upload_of(&answer)?));
        }
        let Some((_, upload)) = &self.part_upload else {
            return Err(refused("no upload part URL"));
        };
        let sha1 = sha1_hex(bytes);
        let extra = [
            ("X-Bz-Part-Number".to_string(), number.to_string()),
            ("X-Bz-Content-Sha1".to_string(), sha1.clone()),
        ];
        let done = post(&upload.url, &upload.token, &extra, Body::Bytes(bytes)).await;
        if done.is_err() {
            self.part_upload = None;
        }
        done.map(|_| sha1)
    }

    /// `b2_finish_large_file` with every part's SHA-1, in order.
    pub(crate) async fn finish_large(&self, file_id: &str, sha1s: &[String]) -> Outcome<()> {
        self.call(
            "b2_finish_large_file",
            json!({ "fileId": file_id, "partSha1Array": sha1s }),
        )
        .await
        .map(|_| ())
    }

    /// `b2_cancel_large_file`: drops an unfinished large file's parts. A finished file is
    /// never deleted.
    pub(crate) async fn cancel_large(&self, file_id: &str) -> Outcome<()> {
        self.call("b2_cancel_large_file", json!({ "fileId": file_id }))
            .await
            .map(|_| ())
    }
}

fn upload_of(answer: &Value) -> Outcome<Upload> {
    let url = answer["uploadUrl"]
        .as_str()
        .filter(|url| pure::b2_url(url))
        .ok_or_else(|| refused("B2 gave no upload URL"))?;
    let token = answer["authorizationToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| refused("B2 gave no upload token"))?;
    Ok(Upload {
        url: url.to_string(),
        token: token.to_string(),
    })
}
