//! Control requests shared by core and the instance Data Worker.

use serde::{Deserialize, Serialize};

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
    Probe {
        instance: String,
    },
    Accounts {
        instance: String,
    },
}

impl Command {
    pub fn instance(&self) -> &str {
        match self {
            Self::Start { instance, .. }
            | Self::Probe { instance }
            | Self::Accounts { instance } => instance,
        }
    }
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
