//! Signed authorization from an instance Worker before serving a protected mount.
use futures_util::StreamExt;
use pigeon_core::{secrets_store, sign, site_auth};
use serde::Deserialize;
use serde_json::{Value, json};
use worker::{Headers, Method, Request, Response, Result};

use super::{SitePasskeys, bad};
use crate::{instances, users::directory};
use instances::record::Target;

pub const PATH: &str = "/internal/site-mount-auth";
const HEADER: &str = "X-Pigeon-Mount-Auth";
const BODY_MAX: usize = 40 * 1024;
const FRESH_MS: u64 = 45_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    host: String,
    segment: String,
    method: String,
    path: String,
    search: String,
    cookie: String,
    origin: String,
    fetch_site: String,
    body: Value,
}

#[derive(Deserialize)]
struct Applied {
    instance: String,
    site: String,
    bucket: String,
    protected: bool,
}

fn answer(response: Response) -> Result<Response> {
    let headers = response.headers().clone();
    headers.set("Cache-Control", "private, no-store")?;
    headers.set("Cross-Origin-Resource-Policy", "same-origin")?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("Referrer-Policy", "no-referrer")?;
    Ok(response.with_headers(headers))
}

fn deny(status: u16) -> Result<Response> {
    answer(Response::empty()?.with_status(status))
}

fn html(body: &str, status: u16) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Content-Type", "text/html; charset=utf-8")?;
    headers.set(
        "Content-Security-Policy",
        "default-src 'none'; script-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
    )?;
    answer(
        Response::ok(body)?
            .with_status(status)
            .with_headers(headers),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn ceremony_page(segment: &str, mode: &str, value: &str) -> String {
    let (title, action, ceremony, field) = if mode == "enrol" {
        ("Register passkey", "enrol", "create", "code")
    } else {
        ("Sign in with passkey", "sign-in", "get", "next")
    };
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8><title>{title}</title>\
        <h1>{title}</h1><button data-base=\"/{segment}/_pigeon/{action}\" \
        data-ceremony=\"{ceremony}\" data-key=\"{field}\" data-value=\"{}\">{title}</button>\
        <p data-status role=status></p><script defer src=\"/{segment}/_pigeon/passkey.js\"></script>",
        escape(value)
    )
}

async fn bytes(request: &mut Request) -> Result<Option<Vec<u8>>> {
    let mut stream = request.stream()?;
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > BODY_MAX {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn signature(raw: &str, now: u64) -> Option<(&str, Vec<u8>)> {
    let (time, tag) = raw.strip_prefix("t=")?.split_once(",v1=")?;
    let at = time.parse::<u64>().ok()?;
    if time.len() != 13 || tag.len() != 64 || now.abs_diff(at) > FRESH_MS {
        return None;
    }
    Some((time, sign::unhex(tag)?))
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253 && host.contains('.') && host.split('.').all(instances::record::label)
}

fn verify(key: &str, signed: (&str, Vec<u8>), body: &[u8]) -> bool {
    let (time, tag) = signed;
    let mut message = time.as_bytes().to_vec();
    message.push(b'\n');
    message.extend_from_slice(body);
    sign::equal(&sign::hmac_sha256(key.as_bytes(), &message), &tag)
}

/// Browser checks are applied to every ceremony POST, including sign-out.
pub fn ceremony_origin(host: &str, origin: &str, fetch_site: &str) -> bool {
    fetch_site == "same-origin" && origin == format!("https://{host}")
}

#[allow(clippy::too_many_arguments)]
/// An authorized asset or missing object passes through to the mounted release. Everything else
/// is answered by the broker before the instance Worker can read the bucket.
pub fn mount_gate(
    config: &site_auth::Config,
    method: &str,
    path: &str,
    segment: &str,
    cookie: Option<&str>,
    key: &[u8; 32],
    scope: &str,
    host: &str,
    now: i64,
) -> Option<site_auth::Gate> {
    let prefix = format!("/{segment}");
    let path = path.strip_prefix(&prefix)?.strip_prefix('/')?;
    let signed_in = site_auth::mount_cookie(scope, cookie)
        .and_then(|value| site_auth::verify(key, host, value, now))
        .and_then(|session| {
            site_auth::split_subject(&session.user_id)
                .map(|(kind, id)| site_auth::allowed(config, host, id, kind))
        })
        .unwrap_or(false);
    Some(site_auth::gate(
        Some(config),
        method,
        &format!("/{path}"),
        signed_in,
    ))
}

async fn applied(env: &worker::Env, host: &str, segment: &str) -> Result<Option<Applied>> {
    if !valid_host(host) || !instances::record::label(segment) {
        return Ok(None);
    }
    let value = directory(
        env,
        "setting.get",
        json!({"key": instances::site_mount::applied_key(host, segment)}),
    )
    .await?;
    Ok(value
        .as_str()
        .and_then(|value| serde_json::from_str(value).ok()))
}

async fn selected(
    env: &worker::Env,
    host: &str,
    segment: &str,
    applied: &Applied,
) -> Result<Option<(String, site_auth::Config)>> {
    if !applied.protected {
        return Ok(None);
    }
    let Some(instance) = instances::one(env, &applied.instance).await? else {
        return Ok(None);
    };
    let Some(site) = instance.sites.iter().find(|site| {
        site.name == applied.site
            && site.bucket == applied.bucket
            && site.auth.as_deref() == Some("passkey")
            && site.targets.iter().any(|target| {
                matches!(
                    target, Target::PathMount { hostname, segment: mounted }
                        if hostname == host && mounted == segment
                )
            })
    }) else {
        return Ok(None);
    };
    let scope = site_auth::mount_binding(&instance.id, &site.name, host, segment);
    Ok(Some((
        scope,
        site_auth::Config {
            allow: site.allow.clone(),
        },
    )))
}

/// The exact installed binding reused by visitor-management operations.
pub(super) async fn approved(
    env: &worker::Env,
    host: &str,
    segment: &str,
) -> Result<Option<(String, site_auth::Config)>> {
    let Some(applied) = applied(env, host, segment).await? else {
        return Ok(None);
    };
    selected(env, host, segment, &applied).await
}

pub async fn handle(env: &worker::Env, mut request: Request) -> Result<Response> {
    if request.method() != Method::Post {
        return deny(405);
    }
    let now = worker::Date::now().as_millis();
    let raw = request.headers().get(HEADER)?.unwrap_or_default();
    let Some(signed) = signature(&raw, now) else {
        return deny(401);
    };
    let Some(bytes) = bytes(&mut request).await? else {
        return deny(400);
    };
    let Ok(check) = serde_json::from_slice::<Check>(&bytes) else {
        return deny(400);
    };
    if !valid_host(&check.host) || !instances::record::label(&check.segment) {
        return deny(404);
    }
    let Some(applied) = applied(env, &check.host, &check.segment).await? else {
        return deny(404);
    };
    if !applied.protected {
        return deny(404);
    }
    let site_key = secrets_store::site_key(env).await?;
    let secret = site_auth::mount_secret(
        &site_key,
        &applied.instance,
        &applied.site,
        &check.host,
        &check.segment,
    );
    if !verify(&secret, signed, &bytes) {
        return deny(401);
    }
    let Some((scope, config)) = selected(env, &check.host, &check.segment, &applied).await? else {
        return deny(404);
    };
    let session = site_auth::session_key(&site_key, &scope);
    let now = i64::try_from(now).map_err(|_| bad("site access time unavailable"))?;
    let Some(gate) = mount_gate(
        &config,
        &check.method,
        &check.path,
        &check.segment,
        Some(&check.cookie),
        &session,
        &scope,
        &check.host,
        now,
    ) else {
        return deny(404);
    };
    match gate {
        site_auth::Gate::Pass if matches!(check.method.as_str(), "GET" | "HEAD") => deny(204),
        site_auth::Gate::Pass => deny(405),
        site_auth::Gate::Unauthorized => deny(401),
        site_auth::Gate::SignIn => {
            let next =
                site_auth::mounted_next(&check.segment, &format!("{}{}", check.path, check.search));
            html(&ceremony_page(&check.segment, "sign-in", &next), 401)
        }
        site_auth::Gate::Reserved(reserved) => {
            if check.method == "POST"
                && !ceremony_origin(&check.host, &check.origin, &check.fetch_site)
            {
                return deny(403);
            }
            ceremonies(env, &check, &config, &scope, &session, now, reserved).await
        }
    }
}

async fn ceremonies(
    env: &worker::Env,
    check: &Check,
    config: &site_auth::Config,
    scope: &str,
    key: &[u8; 32],
    now: i64,
    reserved: site_auth::Reserved,
) -> Result<Response> {
    use site_auth::Reserved::*;
    let root = format!("/{}/", check.segment);
    let query = worker::Url::parse(&format!("https://mount.invalid{root}{}", check.search)).ok();
    let query = |field: &str| {
        query
            .as_ref()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(k, _)| k == field)
                    .map(|(_, value)| value.into_owned())
            })
            .unwrap_or_default()
    };
    match reserved {
        Script => {
            let response = Response::ok(pigeon_core::webauthn::BROWSER_SCRIPT)?;
            response
                .headers()
                .set("Content-Type", "text/javascript; charset=utf-8")?;
            return answer(response);
        }
        SignInPage => {
            let next = site_auth::mounted_next(&check.segment, &query("next"));
            return html(&ceremony_page(&check.segment, "sign-in", &next), 200);
        }
        SignOut => {
            let response = Response::from_json(&json!({"redirect": root}))?;
            response
                .headers()
                .set("Set-Cookie", &site_auth::clear_mount_cookie(scope))?;
            return answer(response);
        }
        _ => (),
    }
    let step = match reserved {
        SignInBegin => "sign_in_begin",
        SignInFinish => "sign_in_finish",
        EnrolPage => "enrol_peek",
        EnrolBegin => "enrol_begin",
        EnrolFinish => "enrol_finish",
        _ => return deny(404),
    };
    let mut args = check.body.clone();
    if !args.is_object() {
        args = json!({});
    }
    args["step"] = json!(step);
    if reserved == EnrolPage {
        args["code"] = json!(query("code"));
    }
    let passkeys = SitePasskeys {
        zone: String::new(),
    };
    let result = match passkeys
        .run_scope(env, &check.host, scope, config, &args)
        .await
    {
        Ok(value) => value,
        Err(error) => {
            return answer(
                Response::from_json(&json!({"error":error.to_string()}))?.with_status(400),
            );
        }
    };
    if reserved == EnrolPage {
        return html(&ceremony_page(&check.segment, "enrol", &query("code")), 200);
    }
    if reserved == SignInFinish {
        let (Some(id), Some(kind)) = (
            result["user"]["id"].as_str(),
            result["user"]["kind"].as_str(),
        ) else {
            return deny(403);
        };
        if result["site_scope"] != scope || !site_auth::allowed(config, &check.host, id, kind) {
            return deny(403);
        }
        let cookie = site_auth::issue(key, &check.host, &site_auth::subject(kind, id), now);
        let next =
            site_auth::mounted_next(&check.segment, args["next"].as_str().unwrap_or_default());
        let response = Response::from_json(&json!({"redirect": next}))?;
        response
            .headers()
            .set("Set-Cookie", &site_auth::set_mount_cookie(scope, &cookie))?;
        return answer(response);
    }
    answer(Response::from_json(&result)?)
}
