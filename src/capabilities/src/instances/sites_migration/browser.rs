//! A temporary console-authenticated view of the staged release.

use lol_html::{RewriteStrSettings, element, rewrite_str};
use worker::{Headers, Method, Request, Response, Result, Url};

use super::{Context, staged_file};

pub const BROWSER_PATH: &str = "/site-stage-preview/";

pub async fn serve(cx: &Context<'_>, host: &str, req: Request) -> Result<Response> {
    let url = req.url()?;
    if url.host_str() != Some(host) || !matches!(req.method(), Method::Get | Method::Head) {
        return Response::error("not found", 404);
    }
    let Some((id, path)) = url
        .path()
        .strip_prefix(BROWSER_PATH)
        .and_then(|rest| rest.split_once('/'))
        .filter(|(id, _)| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
    else {
        return Response::error("not found", 404);
    };
    let Some(person) = crate::console::signed_person(cx.env, &req).await? else {
        return Response::error(
            "Sign in to the Pigeon console to view the staged site.",
            401,
        );
    };
    if crate::users::require_admin(cx.env, &person, "view staged site")
        .await
        .is_err()
    {
        return Response::error("not found", 404);
    }

    let path = format!("/{path}");
    let Ok((Some(file), source)) = staged_file(cx, host, &person, id, &path, true).await else {
        return Response::error("No authorized staged preview is available.", 404);
    };
    let prefix = format!("{BROWSER_PATH}{id}/");
    let csp = format!(
        "sandbox allow-same-origin; default-src 'none'; script-src 'none'; object-src 'none'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
         img-src https://{host}{prefix} data:; style-src https://{host}{prefix} 'unsafe-inline'; \
         font-src https://{host}{prefix}"
    );
    let headers = Headers::new();
    headers.set("Content-Security-Policy", &csp)?;
    headers.set("Cache-Control", "private, no-store")?;
    headers.set("Referrer-Policy", "no-referrer")?;
    headers.set("Cross-Origin-Resource-Policy", "same-origin")?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("X-Pigeon-Preview-Release", &file.release)?;
    let body = if req.method() == Method::Head {
        Vec::new()
    } else if file.entry.content_type.starts_with("text/html") {
        let Ok(html) = std::str::from_utf8(&file.body) else {
            return Response::error("The staged HTML is not UTF-8.", 502);
        };
        let Ok(html) = render(&source, &path, &prefix, html) else {
            return Response::error("The staged HTML could not be rendered safely.", 502);
        };
        html.into_bytes()
    } else {
        file.body
    };
    let content_type = file
        .entry
        .content_type
        .split(';')
        .next()
        .unwrap_or_default();
    if content_type == "text/html" {
        headers.set("Content-Type", "text/html; charset=utf-8")?;
    } else if matches!(
        content_type,
        "text/css"
            | "image/png"
            | "image/jpeg"
            | "image/webp"
            | "image/gif"
            | "image/avif"
            | "image/svg+xml"
            | "image/x-icon"
            | "font/woff"
            | "font/woff2"
    ) {
        headers.set("Content-Type", content_type)?;
    } else {
        headers.set("Content-Type", "application/octet-stream")?;
        headers.set("Content-Disposition", "attachment")?;
    }
    Ok(Response::from_bytes(body)?
        .with_headers(headers)
        .with_status(file.status))
}

/// Keep links and visual resources inside the preview of the same staged release.
pub fn render(
    canonical: &str,
    path: &str,
    prefix: &str,
    html: &str,
) -> std::result::Result<String, String> {
    let root =
        Url::parse(&format!("{}/", canonical.trim_end_matches('/'))).map_err(|e| e.to_string())?;
    let page = root
        .join(path.trim_start_matches('/'))
        .map_err(|e| e.to_string())?;
    let rewrite = element!("[href], [src], [poster], [srcset]", |el| {
        for attr in ["href", "src", "poster"] {
            let Some(value) = el.get_attribute(attr) else {
                continue;
            };
            let target = page.join(&value).ok();
            let local = target
                .as_ref()
                .filter(|target| target.origin() == root.origin())
                .and_then(|target| {
                    target.path().strip_prefix(root.path()).or_else(|| {
                        (target.path() == root.path().trim_end_matches('/')).then_some("")
                    })
                });
            if let (Some(target), Some(local)) = (target.as_ref(), local) {
                let query = target.query().map_or_else(String::new, |q| format!("?{q}"));
                let fragment = target
                    .fragment()
                    .map_or_else(String::new, |f| format!("#{f}"));
                el.set_attribute(attr, &format!("{prefix}{local}{query}{fragment}"))?;
            } else {
                el.remove_attribute(attr);
            }
        }
        el.remove_attribute("srcset");
        Ok(())
    });
    rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!(
                    "base, script, iframe, frame, object, embed, meta[http-equiv]",
                    |el| {
                        el.remove();
                        Ok(())
                    }
                ),
                rewrite,
            ],
            ..RewriteStrSettings::new()
        },
    )
    .map_err(|e| e.to_string())
}
