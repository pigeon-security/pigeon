//! Render generated site URLs in the mount's namespace while keeping release keys relative.

use lol_html::{RewriteStrSettings, element, rewrite_str};
use serde_json::Value;

use super::{Problem, Rendered, Template};

fn local_url(prefix: &str, value: &str) -> Option<String> {
    let value = value.trim_matches(|c: char| c.is_ascii_control() || c == ' ');
    if !value.starts_with('/') || value.starts_with("//") || value.starts_with("/\\") {
        return None;
    }
    // Resolve dot segments at the site's root before adding the mount. Browser URL
    // normalization would otherwise let a root-relative link escape its own mount.
    let path = worker::Url::parse(&format!("https://mount.invalid{value}")).ok()?;
    Some(format!(
        "{prefix}{}",
        path.as_str().strip_prefix("https://mount.invalid")?
    ))
}

// A srcset URL consumes characters up to whitespace. Only trailing commas end a
// candidate at that point, so a data URL's embedded comma remains part of the URL.
fn srcset(prefix: &str, text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut offset = 0;
    while offset < bytes.len() {
        let start = offset;
        while offset < bytes.len() && (bytes[offset].is_ascii_whitespace() || bytes[offset] == b',')
        {
            offset += 1;
        }
        out.push_str(&text[start..offset]);
        let start = offset;
        while offset < bytes.len() && !bytes[offset].is_ascii_whitespace() {
            offset += 1;
        }
        let candidate = &text[start..offset];
        let url = candidate.trim_end_matches(',');
        match local_url(prefix, url) {
            Some(scoped) => out.push_str(&scoped),
            None => out.push_str(url),
        }
        out.push_str(&candidate[url.len()..]);
        if candidate.len() != url.len() {
            continue;
        }
        let descriptor = offset;
        while offset < bytes.len() && bytes[offset] != b',' {
            offset += 1;
        }
        out.push_str(&text[descriptor..offset]);
    }
    out
}

fn html(prefix: &str, text: &str) -> Result<String, String> {
    let rewrite = element!(
        "[href], [src], [action], [formaction], [poster], [cite], [srcset], object[data]",
        |el| {
            for attr in [
                "href",
                "src",
                "action",
                "formaction",
                "poster",
                "cite",
                "data",
            ] {
                if attr == "data" && el.tag_name() != "object" {
                    continue;
                }
                if let Some(url) = el
                    .get_attribute(attr)
                    .and_then(|url| local_url(prefix, &url))
                {
                    el.set_attribute(attr, &url)?;
                }
            }
            if let Some(value) = el.get_attribute("srcset") {
                let scoped = srcset(prefix, &value);
                if scoped != value {
                    el.set_attribute("srcset", &scoped)?;
                }
            }
            Ok(())
        }
    );
    rewrite_str(
        text,
        RewriteStrSettings {
            element_content_handlers: vec![rewrite],
            ..RewriteStrSettings::new()
        },
    )
    .map_err(|e| e.to_string())
}

fn manifest(prefix: &str, text: &str) -> Result<String, String> {
    let mut manifest: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let home = format!("{prefix}/");
    manifest["start_url"] = Value::String(home.clone());
    manifest["scope"] = Value::String(home);
    if let Some(icons) = manifest["icons"].as_array_mut() {
        for icon in icons {
            if let Some(url) = icon["src"].as_str().and_then(|url| local_url(prefix, url)) {
                icon["src"] = Value::String(url);
            }
        }
    }
    Ok(serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())? + "\n")
}

pub(crate) fn apply(rendered: &mut Rendered, base_url: &str) -> Result<(), Problem> {
    let Some(prefix) = pigeon_core::site_publish::mount_prefix(base_url) else {
        return Ok(());
    };
    for (file, (bytes, kind)) in &mut rendered.files {
        let rewrite: fn(&str, &str) -> Result<String, String> = if kind.starts_with("text/html") {
            html
        } else if rendered.kind == Template::Blog && file == "manifest.json" {
            manifest
        } else if rendered.kind == Template::Landing && file == pigeon_landing::CSS_PATH {
            // Shared apex artwork is root-relative in the embedded landing stylesheet.
            |prefix, text| {
                Ok(text.replace(
                    "url(\"/mark/head.webp\")",
                    &format!("url(\"{prefix}/mark/head.webp\")"),
                ))
            }
        } else {
            continue;
        };
        let error = |message| Problem {
            file: file.clone(),
            message,
        };
        let text = std::str::from_utf8(bytes).map_err(|e| error(e.to_string()))?;
        *bytes = rewrite(prefix, text).map_err(error)?.into_bytes();
    }
    let revision = include_str!("mount.rs");
    rendered.renderer_digest =
        pigeon_core::oauth::hash(&format!("{}\n{revision}", rendered.renderer_digest));
    Ok(())
}
