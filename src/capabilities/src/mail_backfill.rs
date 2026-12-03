//! Signed control from the unified approvals console to the owning Data Worker.

use pigeon_ingest::mail_backfill::{self as wire, Command};
use serde_json::Value;
use worker::{Error, Result};

use crate::Context;

fn bad(message: &str) -> Error {
    Error::RustError(message.into())
}

async fn call(cx: &Context<'_>, command: Command) -> Result<Value> {
    let instance = command.instance();
    let record = crate::instances::one(cx.env, instance).await?;
    let Some(record) = record.filter(|record| {
        crate::data_store::mail_import_enabled(record) && !crate::data_store::inline(record)
    }) else {
        return if matches!(
            command,
            Command::Accounts { .. } | Command::IngestRuns { .. }
        ) {
            Ok(serde_json::json!({"accounts":[]}))
        } else {
            Err(bad(
                "Enable Data Ingest Email on the standalone Data Worker first.",
            ))
        };
    };
    if !matches!(
        command,
        Command::Accounts { .. } | Command::IngestRuns { .. }
    ) && crate::data_store::mail_import_audit_bucket(&record).is_none()
    {
        return Err(bad(
            "Set up the space's private Jobs audit bucket and apply its Data plan.",
        ));
    }
    let (url, key) = crate::data_store::reach(cx.env, &record).await?;
    let answer = crate::ingest::net::data_post(
        &url,
        wire::PATH,
        &key,
        worker::Date::now().as_millis() as i64,
        &serde_json::to_value(command)?,
    )
    .await?;
    serde_json::from_str(&answer)
        .map_err(|_| bad("The Data Worker did not answer. Apply the current Data plan."))
}

pub struct Start<'a> {
    pub instance: &'a str,
    pub provider: &'a str,
    pub account: &'a str,
    pub password: Option<&'a str>,
    pub export_prefix: Option<&'a str>,
    pub approval: &'a str,
    pub dry_run: bool,
}

/// Called only by the owner-approved console action after passkey verification.
pub async fn start(cx: &Context<'_>, request: Start<'_>) -> Result<Value> {
    let Start {
        instance,
        provider,
        account,
        password,
        export_prefix,
        approval,
        dry_run,
    } = request;
    if !wire::valid_input(provider, account, password, export_prefix) {
        return Err(bad(
            "Choose a supported provider and enter its required account input.",
        ));
    }
    call(
        cx,
        Command::Start {
            instance: instance.into(),
            run: format!(
                "{}{}",
                if dry_run { "email-dry-" } else { "email-" },
                pigeon_core::sign::hex(&pigeon_core::sign::hmac_sha256(
                    b"pigeon-mail-backfill-id",
                    approval.as_bytes()
                ))
            ),
            provider: provider.into(),
            account: account.into(),
            password: password.map(str::to_owned),
            export_prefix: export_prefix.map(str::to_owned),
            dry_run,
        },
    )
    .await
}

/// Called by the read-only Data settings view after instance membership verification.
pub async fn accounts(cx: &Context<'_>, instance: &str) -> Result<Value> {
    call(
        cx,
        Command::Accounts {
            instance: instance.into(),
        },
    )
    .await
}

/// Confirms the owning Worker has the private Jobs bucket and can reach its durable scheduler.
pub async fn probe(cx: &Context<'_>, instance: &str) -> Result<Value> {
    call(
        cx,
        Command::Probe {
            instance: instance.into(),
        },
    )
    .await
}

/// Mail runs keep their registry in the owning Data Worker's scheduler.
pub(crate) async fn ingest_runs(
    cx: &Context<'_>,
    instance: &str,
    run: Option<&str>,
    report: bool,
) -> Result<Value> {
    call(
        cx,
        Command::IngestRuns {
            instance: instance.into(),
            run: run.map(str::to_owned),
            report,
        },
    )
    .await
}

/// Called by the owner-approved console card after passkey verification.
pub async fn reparse(
    cx: &Context<'_>,
    instance: &str,
    after: Option<&str>,
    approval: &str,
) -> Result<Value> {
    let digest = pigeon_core::sign::hex(&pigeon_core::sign::hmac_sha256(
        b"pigeon-mail-reparse-id",
        format!("{approval}\n{}", after.unwrap_or_default()).as_bytes(),
    ));
    call(
        cx,
        Command::Reparse {
            instance: instance.into(),
            run: format!("mail-reparse-{digest}"),
            after: after.map(str::to_owned),
        },
    )
    .await
}

pub async fn reparse_status(cx: &Context<'_>, instance: &str, run: &str) -> Result<Value> {
    if !wire::valid_reparse_run(run) {
        return Err(bad("use the run id returned by the reparse card"));
    }
    call(
        cx,
        Command::ReparseStatus {
            instance: instance.into(),
            run: run.into(),
        },
    )
    .await
}
