//! Read named source secrets only in the account whose Data Worker binds them.

use pigeon_core::s3;
use pigeon_ingest::{
    protocol,
    source_credentials::{self as wire, Bound, Reference, SOURCES_BINDING, Verify},
};
use serde_json::json;
use worker::{Env, Method, Request, Response, Result};

use crate::fail;

pub(crate) async fn open(env: &Env, reference: &Reference) -> Result<(Bound, s3::Keys)> {
    open_coded(env, reference)
        .await
        .map_err(|(_, code)| fail(format!("the source is unavailable ({code})")))
}

/// [`open`], with why it failed as a status and a reason code: 409 when the deployment or the
/// owning account's slot does not hold the approved source (not worth trying again), 503 when
/// the Secrets Store did not answer (a runner tries again).
async fn open_coded(
    env: &Env,
    reference: &Reference,
) -> std::result::Result<(Bound, s3::Keys), (u16, &'static str)> {
    let config = env
        .var(SOURCES_BINDING)
        .map_err(|_| (409, "source_not_bound"))?
        .to_string();
    let sources: Vec<Bound> =
        serde_json::from_str(&config).map_err(|_| (409, "source_not_bound"))?;
    let Some(bound) = sources
        .into_iter()
        .find(|bound| &bound.reference == reference)
    else {
        return Err((409, "source_not_bound"));
    };
    let value = env
        .secret_store(&bound.slot)
        .map_err(|_| (409, "source_slot_not_bound"))?
        .get()
        .await
        .map_err(|_| (503, "source_key_unavailable"))?
        .ok_or((409, "source_key_not_set"))?;
    let keys = s3::parse_keys(&value).map_err(|_| (409, "source_key_invalid"))?;
    Ok((bound, keys))
}

/// A runner read refused with `status` and the reason `code` (never an object key), as JSON
/// `{"error": "<code>: <text>"}`: the runner keeps both in its error.
fn refuse(status: u16, code: &str, text: &str) -> Result<Response> {
    Ok(Response::from_json(&json!({ "error": format!("{code}: {text}") }))?.with_status(status))
}

/// Verify read access with one bounded listing. The result never includes object names or keys.
pub(crate) async fn verify(req: &mut Request, env: &Env) -> Result<Response> {
    let Some(signature) = req.headers().get(protocol::SIGNATURE_HEADER)? else {
        return Response::error("not found", 404);
    };
    let Some(body) = crate::managed_dest::bounded_body(req, 4_096).await? else {
        return Response::error("invalid source request length", 400);
    };
    let key = env.secret("DATA_KEY")?.to_string();
    if protocol::verify(
        &signature,
        "POST",
        wire::READY_PATH,
        &body,
        key.as_bytes(),
        crate::now_ms(),
    )
    .is_err()
    {
        return Response::error("not found", 404);
    }
    let request: Verify = serde_json::from_slice(&body)?;
    if request.instance != env.var("INSTANCE")?.to_string() {
        return Response::error("not found", 404);
    }
    let (bound, keys) = match open(env, &request.reference).await {
        Ok(source) => source,
        Err(_) => return Response::error("the reviewed source credential is unavailable", 409),
    };
    let Some(base) = bound.endpoint() else {
        return Response::error("the approved source provider is invalid", 409);
    };
    if bound.provider == "backblaze"
        && s3::verify_backblaze_read_key(&base, &bound.bucket, &bound.prefix, &keys)
            .await
            .is_err()
    {
        return Response::error(
            "Backblaze must confirm a read-only key for the approved bucket and prefix",
            422,
        );
    }
    let endpoint = s3::Endpoint {
        base,
        region: bound.region,
    };
    let path = s3::object_path(&bound.bucket, "");
    let is_sample = request.prefix.is_some();
    let prefix = request.prefix.as_deref().unwrap_or(&bound.prefix);
    if !prefix.starts_with(&bound.prefix)
        || prefix.len() > 1024
        || prefix.chars().any(char::is_control)
    {
        return Response::error("the requested prefix is outside the approved source", 400);
    }
    let query = s3::list_objects_query(
        Some(prefix).filter(|prefix| !prefix.is_empty()),
        None,
        if is_sample { 1000 } else { 1 },
        None,
    );
    let result = list(&endpoint, &path, &query, &keys).await;
    match result {
        Ok(mut listing) if is_sample => {
            // The planners need only sizes, count, and whether the page was truncated.
            for object in &mut listing.objects {
                object.key.clear();
                object.etag.clear();
                object.last_modified.clear();
            }
            listing.prefixes.clear();
            listing.next = listing.next.map(|_| "more".into());
            Response::from_json(&listing)
        }
        Ok(_) => Response::from_json(
            &json!({ "instance": request.instance, "source_pin": request.reference, "read_access": true, "runner_read": 1 }),
        ),
        Err(_) => Response::error("the provider did not allow the bounded listing", 422),
    }
}

/// Approve a Spaces origin and path before signing any HEAD on it.
fn head_endpoint(bound: &Bound) -> Option<s3::Endpoint> {
    if bound.provider != "digitalocean" {
        return None;
    }
    pigeon_cloud::digitalocean_spaces::Binding {
        region: bound.region.clone(),
        bucket: bound.bucket.clone(),
        prefix: bound.prefix.clone(),
    }
    .validate()
    .ok()?;
    Some(s3::Endpoint {
        base: bound.endpoint()?,
        region: bound.region.clone(),
    })
}

/// Sample only the requested objects. No listing or LIST-shaped probe is needed.
pub(crate) async fn head_sample(req: &mut Request, env: &Env) -> Result<Response> {
    let Some(signature) = req.headers().get(protocol::SIGNATURE_HEADER)? else {
        return Response::error("not found", 404);
    };
    let Some(body) = crate::managed_dest::bounded_body(req, wire::REQUEST_MAX as u64).await? else {
        return Response::error("invalid source request length", 400);
    };
    let key = env.secret("DATA_KEY")?.to_string();
    if protocol::verify(
        &signature,
        "POST",
        wire::HEAD_SAMPLE_PATH,
        &body,
        key.as_bytes(),
        crate::now_ms(),
    )
    .is_err()
    {
        return Response::error("not found", 404);
    }
    let Ok(request) = serde_json::from_slice::<wire::HeadSample>(&body) else {
        return Response::error("invalid source HEAD sample", 400);
    };
    if request.instance != env.var("INSTANCE")?.to_string() {
        return Response::error("not found", 404);
    }
    if request.keys.len() > wire::HEAD_SAMPLE_KEYS {
        return Response::error("too many keys in the source HEAD sample", 400);
    }
    let (bound, keys) = match open_coded(env, &request.reference).await {
        Ok(source) => source,
        Err((status, code)) => return refuse(status, code, "the source credential is unavailable"),
    };
    let Some(endpoint) = head_endpoint(&bound) else {
        return Response::error("invalid Spaces source binding", 409);
    };
    if let Some(code) = request
        .keys
        .iter()
        .find_map(|key| wire::scoped_key_refusal(&bound.prefix, key))
    {
        return refuse(403, code, "an object key in the sample cannot be signed");
    }
    let objects = match s3::head_objects(&endpoint, &bound.bucket, &request.keys, &keys).await {
        Ok(objects) => objects,
        Err(e) => return refuse(502, "source_head_failed", &e.to_string()),
    };
    let mut response = Response::from_json(&wire::HeadSampleReply {
        head_version: wire::HEAD_VERSION,
        instance: request.instance,
        reference: request.reference,
        objects,
    })?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}

async fn list(
    endpoint: &s3::Endpoint,
    path: &str,
    query: &[(String, String)],
    keys: &s3::Keys,
) -> Result<s3::Listing> {
    use worker::{Fetch, Headers, Request, RequestInit, RequestRedirect};
    let headers = Headers::new();
    let date = s3::amz_date(worker::js_sys::Date::now());
    let signed = s3::sign(
        "GET",
        endpoint,
        path,
        query,
        &[],
        s3::EMPTY_SHA256,
        keys,
        &date,
    );
    for (name, value) in signed.iter().filter(|(name, _)| name.as_str() != "host") {
        headers.set(name, value)?;
    }
    let encoded = query
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                s3::uri_encode(key, true),
                s3::uri_encode(value, true)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("{}{path}?{encoded}", endpoint.base);
    let mut init = RequestInit::new();
    init.with_method(Method::Get)
        .with_headers(headers)
        .with_redirect(RequestRedirect::Manual);
    let mut response = Fetch::Request(Request::new_with_init(&url, &init)?)
        .send()
        .await?;
    if response.status_code() != 200 {
        return Err(fail("the provider refused the listing"));
    }
    s3::parse_list_objects(&response.text().await?)
}

/// Serve a runner's approved source in the owning account. Sign only a single object URL
/// at a time. The object bytes go directly from the provider to the runner.
pub(crate) async fn runner_read(req: &mut Request, env: &Env) -> Result<Response> {
    let Some(auth) = req.headers().get("authorization")? else {
        return Response::error("not found", 404);
    };
    let Some(token) = auth.strip_prefix("Bearer ") else {
        return Response::error("not found", 404);
    };
    let now = crate::now_ms();
    let instance = env.var("INSTANCE")?.to_string();
    let key = env.secret("DATA_KEY")?.to_string();
    let Some(grant) = wire::authenticate(token, key.as_bytes(), &instance, now) else {
        return Response::error("not found", 404);
    };
    let Some(body) = crate::managed_dest::bounded_body(req, wire::REQUEST_MAX as u64).await? else {
        return Response::error("invalid source request length", 400);
    };
    let Ok(read) = serde_json::from_slice::<wire::Read>(&body) else {
        return Response::error("invalid source read", 400);
    };
    let (bound, keys) = match open_coded(env, &grant.reference).await {
        Ok(source) => source,
        Err((status, code)) => {
            return refuse(
                status,
                code,
                "the approved source generation is unavailable",
            );
        }
    };
    if !grant.within(&bound) {
        return refuse(409, "source_scope_changed", "source scope changed");
    }
    let Some(base) = bound.endpoint() else {
        return Response::error("invalid source endpoint", 409);
    };
    let endpoint = s3::Endpoint {
        base,
        region: bound.region.clone(),
    };
    match read {
        wire::Read::List { after, cursor } => {
            if grant.keys.is_some() {
                return refuse(
                    403,
                    "outside_keys",
                    "an exact-key run cannot list the bucket",
                );
            }
            if after
                .as_deref()
                .is_some_and(|key| !grant.permits(&bound, key))
            {
                return Response::error("listing start falls outside the approved prefix", 400);
            }
            let mut query =
                s3::list_objects_query(Some(&grant.prefix), None, 1000, cursor.as_deref());
            if let (Some(after), None) = (after, cursor) {
                query.push(("start-after".into(), after));
            }
            let path = s3::object_path(&bound.bucket, "");
            match list(&endpoint, &path, &query, &keys).await {
                Ok(page)
                    if page
                        .objects
                        .iter()
                        .all(|object| object.key.starts_with(&grant.prefix)) =>
                {
                    match serde_json::to_vec(&page) {
                        Ok(bytes) if bytes.len() <= wire::RESPONSE_MAX => {
                            let headers = worker::Headers::new();
                            headers.set("content-type", "application/json")?;
                            headers.set("cache-control", "no-store")?;
                            Ok(Response::from_bytes(bytes)?.with_headers(headers))
                        }
                        _ => Response::error("source page exceeded its limit", 502),
                    }
                }
                _ => Response::error("the provider did not return a scoped listing", 502),
            }
        }
        wire::Read::Head { key } => {
            if let Some(code) = wire::key_refusal(&grant, &bound, &key) {
                return refuse(403, code, "the object key cannot be signed");
            }
            let Some(endpoint) = head_endpoint(&bound) else {
                return Response::error("invalid Spaces source binding", 409);
            };
            let object = match s3::head_object(&endpoint, &bound.bucket, &key, &keys).await {
                Ok(object) => object,
                Err(e) => return refuse(502, "source_head_failed", &e.to_string()),
            };
            let mut response = Response::from_json(&object)?;
            response.headers_mut().set("cache-control", "no-store")?;
            Ok(response)
        }
        wire::Read::Get { key } => {
            if let Some(code) = wire::key_refusal(&grant, &bound, &key) {
                return refuse(403, code, "the object key cannot be signed");
            }
            let Some(lifetime) = grant.get_lifetime(crate::now_ms()) else {
                return refuse(401, "grant_expired", "source grant expired");
            };
            let path = s3::object_path(&bound.bucket, &key);
            let url = s3::presign_get(
                &endpoint,
                &path,
                &keys,
                &s3::amz_date(worker::js_sys::Date::now()),
                lifetime,
            )?;
            let mut response = Response::from_json(&wire::Download { url })?;
            response.headers_mut().set("cache-control", "no-store")?;
            Ok(response)
        }
        // Many single-object URLs in one request: the same check and signature per key, one
        // Secrets Store read for the batch (docs/plans/ingest-bytes.md). A batch with a key
        // refused is refused whole, with that key's reason; the runner signs its keys singly.
        wire::Read::GetMany { keys: wanted } => {
            if !wire::valid_batch(&wanted) {
                // Not 400: a runner reads 400 as a Data Worker without `get_many`.
                return refuse(403, "invalid_batch", "invalid source download batch");
            }
            if let Some(code) = wanted
                .iter()
                .find_map(|key| wire::key_refusal(&grant, &bound, key))
            {
                return refuse(403, code, "a key of the batch cannot be signed");
            }
            let Some(lifetime) = grant.get_lifetime(crate::now_ms()) else {
                return refuse(401, "grant_expired", "source grant expired");
            };
            let date = s3::amz_date(worker::js_sys::Date::now());
            let mut urls = Vec::with_capacity(wanted.len());
            for key in &wanted {
                let path = s3::object_path(&bound.bucket, key);
                urls.push(s3::presign_get(&endpoint, &path, &keys, &date, lifetime)?);
            }
            let mut response = Response::from_json(&wire::Downloads { urls })?;
            response.headers_mut().set("cache-control", "no-store")?;
            Ok(response)
        }
    }
}
