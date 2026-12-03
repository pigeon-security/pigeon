//! Control requests shared by core and the instance Data Worker.

use serde::{Deserialize, Serialize};

pub mod imap;

pub const PATH: &str = "/data/mail-backfill";
pub const PROVIDERS: [&str; 4] = ["gmail", "icloud", "fastmail", "proton"];

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Start {
        instance: String,
        run: String,
        provider: String,
        account: String,
        password: Option<String>,
        export_prefix: Option<String>,
        dry_run: bool,
    },
    IngestRuns {
        instance: String,
        run: Option<String>,
        report: bool,
    },
    Probe {
        instance: String,
    },
    Reparse {
        instance: String,
        run: String,
        after: Option<String>,
    },
    ReparseStatus {
        instance: String,
        run: String,
    },
    Accounts {
        instance: String,
    },
}

impl Command {
    pub fn instance(&self) -> &str {
        match self {
            Self::Start { instance, .. }
            | Self::IngestRuns { instance, .. }
            | Self::Probe { instance }
            | Self::Reparse { instance, .. }
            | Self::ReparseStatus { instance, .. }
            | Self::Accounts { instance } => instance,
        }
    }
}

pub fn ingest_run_id(run: &str) -> bool {
    run.strip_prefix("email-dry-")
        .or_else(|| run.strip_prefix("email-"))
        .is_some_and(|suffix| suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn valid_account(account: &str) -> bool {
    (1..=254).contains(&account.len())
        && account
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\')
}

pub fn export_id(prefix: &str) -> Option<&str> {
    let id = prefix.strip_prefix("mail-exports/")?.strip_suffix('/')?;
    ((1..=80).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(id)
}

pub fn valid_input(
    provider: &str,
    account: &str,
    password: Option<&str>,
    export_prefix: Option<&str>,
) -> bool {
    if !valid_account(account) || !PROVIDERS.contains(&provider) {
        return false;
    }
    if provider == "proton" {
        password.is_none() && export_prefix.and_then(export_id).is_some()
    } else {
        export_prefix.is_none()
            && password.is_some_and(|password| {
                (1..=256).contains(&password.len())
                    && password.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
                    && !password.trim().is_empty()
            })
    }
}

/// A continuation cursor from a completed reparse batch.
pub fn valid_reparse_cursor(cursor: &str) -> bool {
    cursor.len() == 64
        && cursor
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// The run id derived from the passkey-approved card.
pub fn valid_reparse_run(run: &str) -> bool {
    run.strip_prefix("mail-reparse-")
        .is_some_and(valid_reparse_cursor)
}
