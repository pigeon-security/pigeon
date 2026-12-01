//! CI, served by core from the `pigeon-ci` crate: a thin [`Capability`] over [`pigeon_ci::Ci`],
//! so core keeps serving CI's tools and `/ci/` routes itself until it binds `pigeon-ci-gateway`
//! (docs/plans/workers-split.md, phase 4). Core hosts the scheduler and the runners, and acts
//! with the parent token ([`pigeon_ci::Accounts::Parent`]).

pub use pigeon_ci::{
    BINDING, BUILD, Ci, EVENTS, EVENTS_QUEUE, OBJECT, job_grant, job_status, same_build, setup,
    setup_summary, token,
};

use pigeon_core::mcp::Tool;
use serde_json::Value;
use worker::Request;

use crate::expiry::Expiry;
use crate::{Call, Capability, Context, Expiring, Footprint, Serve, Slot};

/// Approved job names for read-only CI on the instance's home Artifacts repository.
#[derive(Clone, Debug, serde::Deserialize, PartialEq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Profile {
    Enabled { jobs: Vec<String> },
    Disabled,
}

type Record = crate::instances::record::Instance;

pub fn scope(instance: &Record) -> std::result::Result<Option<(String, &[String])>, String> {
    use crate::instances::record::{AccountRef, RepoRef};
    let Some(Profile::Enabled { jobs }) = &instance.ci else {
        return Ok(None);
    };
    let (AccountRef::Home, Some(RepoRef::Artifacts { namespace, repo })) =
        (&instance.account, &instance.repo)
    else {
        return Err("CI requires a home-account Artifacts repository".into());
    };
    if jobs.is_empty() || jobs.len() > 64 {
        return Err("CI requires between 1 and 64 approved job names".into());
    }
    let mut unique = std::collections::BTreeSet::new();
    for job in jobs {
        pigeon_ci::config::job_name(job)?;
        if !unique.insert(job) {
            return Err("CI job names must be unique".into());
        }
    }
    Ok(Some((format!("{namespace}/{repo}"), jobs)))
}

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ScopeRequest {
    Read { instance: String },
    Attribute { repo: String, job: String },
}

pub fn resolve_scope(records: &[Record], request: &ScopeRequest) -> Value {
    let mut resolved = records.iter().filter_map(|record| {
        let (repo, jobs) = scope(record).ok().flatten()?;
        let matches = match request {
            ScopeRequest::Read { instance } => &record.id == instance,
            ScopeRequest::Attribute {
                repo: requested,
                job,
            } => &repo == requested && jobs.contains(job),
        };
        matches.then(|| serde_json::json!({ "instance": record.id, "repo": repo, "jobs": jobs }))
    });
    match (resolved.next(), resolved.next()) {
        (Some(scope), None) => scope,
        _ => Value::Null,
    }
}

/// The scope `request` resolves to. A read naming a renamed id (R1's compat window) resolves
/// for the id it was renamed to, and says which id it was asked for (`renamed_from`), so CI's
/// `for_read` accepts it. Attribution resolves by repository, so it names the new id by itself.
pub async fn instance_scope(env: &worker::Env, request: &ScopeRequest) -> worker::Result<Value> {
    let renamed = match request {
        ScopeRequest::Read { instance } => crate::instances::renamed(env, instance).await?,
        ScopeRequest::Attribute { .. } => None,
    };
    Ok(resolve_renamed(
        &crate::instances::all(env).await?,
        request,
        renamed.as_deref(),
    ))
}

/// [`resolve_scope`], for a read naming an id renamed to `renamed` (R1): resolved for the new
/// id, carrying the id asked for as `renamed_from`. Pure.
pub fn resolve_renamed(records: &[Record], request: &ScopeRequest, renamed: Option<&str>) -> Value {
    let (ScopeRequest::Read { instance }, Some(to)) = (request, renamed) else {
        return resolve_scope(records, request);
    };
    let mut scope = resolve_scope(
        records,
        &ScopeRequest::Read {
            instance: to.into(),
        },
    );
    if scope.is_object() {
        scope["renamed_from"] = Value::String(instance.clone());
    }
    scope
}

/// Marks the CI reads in `answer` only when it answers a tools/list on an instance-scoped
/// endpoint; global discovery is left unannotated.
pub fn annotate_discovery(scoped: bool, message: &Value, answer: &mut Value) {
    if scoped && message["method"] == "tools/list" {
        annotate_scoped_discovery(answer);
    }
}

/// Marks the instance-owned CI reads in an MCP tools/list response.
pub fn annotate_scoped_discovery(answer: &mut Value) {
    if let Some(tools) = answer
        .pointer_mut("/result/tools")
        .and_then(Value::as_array_mut)
    {
        for tool in tools {
            if SCOPED_TOOLS.iter().any(|entry| tool["name"] == entry.name) {
                tool["annotations"]["readOnlyHint"] = Value::Bool(true);
            }
        }
    }
}

/// CI's instance-targeted reads: offered by the instance endpoint, and signed with the named
/// instance's context from the global connector ([`crate::instances::tools::TARGETED`]).
pub const SCOPED_TOOLS: &[crate::instances::tools::Registration] = &[
    crate::instances::tools::Registration {
        name: "ci_jobs",
        description: Some("List recent CI jobs owned by this instance."),
        arguments: &["commit", "state", "task", "caller", "limit"],
    },
    crate::instances::tools::Registration {
        name: "ci_status",
        description: Some("Read the status and results of a CI job owned by this instance."),
        arguments: &["id"],
    },
];

/// CI's tools on an instance whose record scopes it. It adds no console view: CI › Jobs was
/// retired, and the timeline shows each landing with its CI jobs (docs/plans/console-timeline.md,
/// phase 8).
pub fn instance_tools(instance: &Record) -> serde_json::Result<crate::instances::tools::Enabled> {
    Ok(crate::instances::tools::Enabled::when(
        scope(instance).ok().flatten().is_some(),
        SCOPED_TOOLS,
        &[],
    ))
}

/// CI as one of core's capabilities.
pub struct Local {
    pub ci: Ci,
}

/// The caller as JSON, as `pigeon_ci` reads it.
fn caller_json(cx: &Context<'_>) -> Option<Value> {
    cx.caller.and_then(|c| serde_json::to_value(c).ok())
}

impl Capability for Local {
    fn name(&self) -> &'static str {
        Ci::NAME
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        pigeon_ci::versions()
    }

    fn tools(&self) -> Vec<Tool> {
        self.ci.tools()
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(async move {
            let caller = caller_json(cx);
            let ccx = self.ci.cx(cx.env, caller.as_ref(), None);
            self.ci.call(&ccx, tool, args).await
        })
    }

    fn routes(&self) -> Vec<&'static str> {
        vec![pigeon_ci::ROUTE]
    }

    fn fetch<'a>(&'a self, cx: &'a Context<'a>, req: Request) -> Serve<'a> {
        Box::pin(self.ci.serve(cx.env, req))
    }

    fn secrets(&self) -> Vec<Slot> {
        self.ci
            .secrets()
            .into_iter()
            .map(|s| Slot {
                name: s.name,
                purpose: s.purpose,
                scopes: crate::remote::intern_scopes(&s.scopes),
            })
            .collect()
    }

    /// The connector that declares `name` answers.
    fn secret_expiry<'a>(&'a self, cx: &'a Context<'a>, name: &'a str) -> Expiring<'a> {
        Box::pin(async move {
            let ccx = self.ci.cx(cx.env, None, None);
            let expiry: Expiry = self.ci.secret_expiry(&ccx, name).await?;
            Ok(expiry)
        })
    }

    fn footprint(&self) -> Footprint {
        serde_json::from_value(self.ci.footprint()).unwrap_or_default()
    }
}

fn job_name_ok(name: &str) -> bool {
    pigeon_ci::config::job_name(name).is_ok()
}

/// CI's options (docs/plans/capability-options.md): the job names it shows. [`scope`] checks
/// their number and that each appears once.
pub const OPTIONS: crate::console::options::Options = {
    use crate::console::options::{On, Options, Pattern, Summary, hint, list};
    Options {
        on: On::State,
        effect: "",
        summary: &[Summary::Count {
            path: "jobs",
            noun: "job",
        }],
        settings: &[hint(
            list(
                "jobs",
                "Job names",
                Pattern {
                    regex: "^[a-z0-9_-]{1,64}$",
                    check: job_name_ok,
                },
                64,
            ),
            "Comma-separated, 1 to 64.",
        )],
        connections: &[],
        checks: &[],
        rules: &[],
        attention: None,
    }
};
