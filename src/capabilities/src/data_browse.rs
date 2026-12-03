//! Catalog reads for an explicitly authorized person on one Data Worker.

use pigeon_core::mcp::Tool;
use pigeon_ingest::browse_call::{self, Op};
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::{
    Context,
    instances::{
        record::Instance,
        tools::{Enabled, Registration},
    },
    membership::{self, Access, Role},
    users::person_of,
};

pub(crate) const DATABASE_STATS: &str = "data_database_stats";
const DATABASE_STATS_DESCRIPTION: &str = "Measure the main and catalog Data databases and check legacy catalog cleanup progress. Returns schema table labels, row counts, byte estimates and job status.";

const TOOLS: &[Registration] = &[
    entry(
        Op::Tree,
        "List one level of the ingest sources, folders, or archives.",
    ),
    entry(
        Op::Stats,
        "Summarize indexed ingest files by kind, size, and source.",
    ),
    entry(
        Op::File,
        "Read an indexed ingest file's paths, runs, or transform links.",
    ),
    entry(Op::RunEntries, "Read file decisions for an ingest run."),
    Registration {
        name: DATABASE_STATS,
        description: Some(DATABASE_STATS_DESCRIPTION),
        arguments: &["table"],
    },
];

const fn entry(op: Op, description: &'static str) -> Registration {
    Registration {
        name: op.name(),
        description: Some(description),
        arguments: op.fields(),
    }
}

fn enabled(instance: &Instance) -> bool {
    crate::data_store::enabled(instance) && !crate::data_store::inline(instance)
}

pub fn instance_tools(instance: &Instance) -> serde_json::Result<Enabled> {
    Ok(Enabled::when(enabled(instance), TOOLS, &[]))
}

pub fn tools() -> Vec<Tool> {
    Op::ALL.into_iter().zip(TOOLS).map(|(op, registration)| {
        let mut properties = serde_json::Map::new();
        properties.insert("instance".into(), json!({"type":"string"}));
        for field in op.fields() {
            let schema = match (*field, op) {
                ("limit", _) => json!({"type":"integer","minimum":1,"maximum":50}),
                ("replay", _) => json!({"type":"boolean"}),
                ("cursor", Op::RunEntries) => json!({"type":"object","additionalProperties":false,
                    "properties":{"part":{"type":"integer","minimum":0},"line":{"type":"integer","minimum":0}},
                    "required":["part","line"]}),
                ("view", Op::File) => json!({"type":"string","enum":["paths","runs","transforms","originals"]}),
                _ => json!({"type":"string"}),
            };
            properties.insert((*field).into(), schema);
        }
        let mut required = vec!["instance"];
        if op == Op::RunEntries { required.push("run"); }
        let mut input_schema = json!({
            "type":"object", "additionalProperties":false, "properties":properties, "required":required
        });
        if op == Op::File {
            input_schema["oneOf"] = json!([{"required":["sha256"]},{"required":["sighting"]}]);
        }
        Tool { name: registration.name, description: registration.description.unwrap_or_default(), input_schema }
    }).chain(std::iter::once(Tool {
        name: DATABASE_STATS,
        description: DATABASE_STATS_DESCRIPTION,
        input_schema: json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "instance":{"type":"string"},
                "table":{
                    "type":"string",
                    "enum":pigeon_ingest::datastore_stats::table_names().collect::<Vec<_>>(),
                    "description":"Request an exact count for one schema table."
                }
            },
            "required":["instance"]
        }),
    })).collect()
}

/// Only an instance owner or explicitly appointed operator. Platform-wide admin status
/// alone is not a data grant.
pub fn allowed(access: &Access, instance: &str) -> bool {
    matches!(
        access.roles.get(membership::key(instance)),
        Some(Role::Owner | Role::Operator)
    )
}

pub async fn require_backfill_owner(
    env: &worker::Env,
    person: &crate::users::User,
    instance: &str,
) -> Result<()> {
    if membership::access(env, &person.id)
        .await?
        .roles
        .get(membership::key(instance))
        == Some(&Role::Owner)
    {
        Ok(())
    } else {
        Err(Error::RustError(
            "Catalog backfill requires an explicit instance owner.".into(),
        ))
    }
}

async fn authorized_instance(cx: &Context<'_>, instance: &str) -> Result<Instance> {
    let bad = |message: &str| Error::RustError(message.into());
    if cx
        .instance
        .is_some_and(|scope| scope.instance() != instance)
    {
        return Err(bad("The Data request belongs to another instance."));
    }
    let person = cx
        .caller
        .and_then(person_of)
        .ok_or_else(|| bad("An authorized person is required."))?;
    if !allowed(&membership::access(cx.env, &person.id).await?, instance) {
        return Err(bad(
            "An explicit instance owner or operator grant is required.",
        ));
    }
    crate::instances::one(cx.env, instance)
        .await?
        .filter(enabled)
        .ok_or_else(|| bad("The request requires an approved standalone Data Worker."))
}

pub(crate) async fn database_stats(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let bad = |message: &str| Error::RustError(message.into());
    let args = args
        .as_object()
        .filter(|args| {
            args.keys()
                .all(|key| matches!(key.as_str(), "instance" | "table"))
        })
        .ok_or_else(|| bad("Supply an instance and optionally one schema table."))?;
    let instance = args
        .get("instance")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("Choose an instance."))?;
    let table = args
        .get("table")
        .map(|table| {
            table
                .as_str()
                .filter(|table| pigeon_ingest::datastore_stats::known_table(table))
                .map(str::to_owned)
                .ok_or_else(|| bad("Choose a known Data schema table."))
        })
        .transpose()?;
    let record = authorized_instance(cx, instance).await?;
    let mut stats = crate::data_store::database_stats(cx.env, &record, table)
        .await
        .map_err(|_| bad("Data database stats are unavailable on this Worker."))?;
    stats["catalog_cleanup"] =
        match crate::data_store::catalog_cleanup_status(cx.env, &record, None).await {
            Ok(Some(status)) => serde_json::to_value(status)?,
            Ok(None) => json!({"state": "unsupported"}),
            Err(_) => json!({"state": "unavailable"}),
        };
    Ok(stats)
}

pub async fn call(cx: &Context<'_>, op: Op, args: &Value) -> Result<Value> {
    let bad = |message: &str| Error::RustError(message.into());
    let mut args = args
        .as_object()
        .cloned()
        .ok_or_else(|| bad("Expected a browse request."))?;
    let instance = args
        .remove("instance")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| bad("Choose an instance."))?;
    let arguments = Value::Object(args);
    if !op.accepts(&arguments) {
        return Err(bad("The browse request has an unknown argument."));
    }
    let record = authorized_instance(cx, &instance).await?;
    let body = serde_json::to_value(browse_call::Request {
        instance,
        op,
        arguments,
    })?;
    if body.to_string().len() > browse_call::MAX_REQUEST {
        return Err(bad("The browse request exceeds its size limit."));
    }
    let (url, key) = crate::data_store::reach(cx.env, &record).await?;
    let answer = crate::ingest::net::data_post(
        &url,
        browse_call::PATH,
        &key,
        worker::Date::now().as_millis() as i64,
        &body,
    )
    .await?;
    if answer.len() > browse_call::MAX_RESPONSE {
        return Err(bad(
            "The browse response exceeds its size limit. Use a smaller page.",
        ));
    }
    serde_json::from_str(&answer).map_err(|_| {
        bad("The Data Worker did not return a browse response. Apply the current instance plan.")
    })
}
