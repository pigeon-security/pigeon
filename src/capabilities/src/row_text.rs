//! Short display text for timeline rows and the compact landing rows they read.

use serde_json::Value;

/// The first nonblank line, without outer whitespace.
pub(crate) fn line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}

/// The first nonblank line of a JSON string, clipped for display.
pub(crate) fn first_line(v: &Value, n: usize) -> Option<String> {
    let line = line(v.as_str()?)?;
    clip_line(line, n)
}

/// A line of at most `n` characters, ending at a word if cut.
pub(crate) fn clip_line(line: &str, n: usize) -> Option<String> {
    if n == 0 {
        return None;
    }
    if line.chars().count() <= n {
        return Some(line.to_string());
    }
    // Reserve one character for the ellipsis and keep only whole words.
    let cut = line.char_indices().nth(n - 1)?.0;
    let prefix = &line[..cut];
    let clipped = if line[cut..].starts_with(char::is_whitespace) {
        prefix.trim_end()
    } else {
        prefix
            .rsplit_once(char::is_whitespace)
            .map_or("", |(head, _)| head.trim_end())
    };
    Some(format!("{clipped}…"))
}

/// Only the status and provider-issued codes may reach the timeline.
pub(crate) struct ProviderFailure<'a> {
    status: &'a str,
    codes: String,
}

impl std::fmt::Display for ProviderFailure<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.status)?;
        if !self.codes.is_empty() {
            write!(f, ": {}", self.codes)?;
        }
        Ok(())
    }
}

/// core::cloudflare::call emits "{path}: {status}: {errors}". The path may be
/// preceded by tool context. Only read codes from the JSON array, never from text.
pub(crate) fn provider_failure(first: &str) -> Option<ProviderFailure<'_>> {
    for (at, _) in first.match_indices(": ") {
        let Some(path) = first[..at].split_whitespace().next_back() else {
            continue;
        };
        if !path.starts_with('/') {
            continue;
        }
        let Some((status, errors)) = first[at + 2..].split_once(": ") else {
            continue;
        };
        if status.len() != 3 || !status.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let errors = serde_json::from_str::<Vec<Value>>(errors).unwrap_or_default();
        let codes = errors
            .iter()
            .filter_map(|e| e["code"].as_i64())
            .take(4)
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Some(ProviderFailure { status, codes });
    }
    for (at, _) in first.match_indices("HTTP ") {
        let rest = &first[at + 5..];
        let Some(status) = rest
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .filter(|s| s.len() == 3)
        else {
            continue;
        };
        if !matches!(status.as_bytes()[0], b'4' | b'5') {
            continue;
        }
        let detail = rest[3..].trim_start_matches([' ', ':']);
        let code = detail
            .strip_prefix("<Code>")
            .unwrap_or(detail)
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next();
        let codes = match code {
            Some(
                code @ ("AccessDenied"
                | "InvalidAccessKeyId"
                | "SignatureDoesNotMatch"
                | "ExpiredToken"
                | "NoSuchBucket"
                | "SlowDown"),
            ) => code.to_string(),
            _ => String::new(),
        };
        return Some(ProviderFailure { status, codes });
    }
    None
}

/// Keep ordinary details, such as why a rebase was refused, but not provider bodies.
pub(crate) fn detail_line(v: &Value, n: usize) -> Option<String> {
    let first = line(v.as_str()?)?;
    if let Some(reason) = provider_failure(first) {
        return Some(format!("Provider request failed ({reason})."));
    }
    clip_line(first, n)
}

/// The row subtitle and the Activity reason key from the same first line.
pub(crate) fn approval_failure(error: &Value) -> (String, &'static str) {
    let Some(first) = error.as_str().and_then(|s| s.lines().next()).map(str::trim) else {
        return ("Execution failed.".into(), "failed");
    };
    if first.starts_with("interrupted while running:") {
        return (
            "Execution was interrupted; check what changed before retrying.".into(),
            "interrupted",
        );
    }
    if let Some(failure) = provider_failure(first) {
        let key = match (failure.status, failure.codes.as_str()) {
            ("401" | "403", _)
            | (
                _,
                "AccessDenied" | "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "ExpiredToken",
            ) => "permission_denied",
            ("429", _) | (_, "SlowDown") => "rate_limited",
            ("404", _) | (_, "NoSuchBucket") => "resource_not_found",
            ("408" | "504", _) => "timed_out",
            _ => "provider_error",
        };
        return (format!("Execution failed ({failure})."), key);
    }
    (
        "Execution failed. See the approval for details.".into(),
        "failed",
    )
}
