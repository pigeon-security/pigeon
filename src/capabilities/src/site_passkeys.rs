//! Passkeys for a site pigeon-sites serves (docs/plans/sites.md, part A). Core holds the
//! Directory, so it does the WebAuthn checks; pigeon-sites asks through the one tool here and
//! decides for itself who may come in. The relying party is the site's own host, so a passkey
//! made for one host cannot sign in on another.

pub mod console;
pub mod mount;

use pigeon_core::{mcp::Tool, site_auth};
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::instances::record;
use crate::passkeys::Passkeys;
use crate::users::{User, directory};
use crate::{Call, Capability, Context, arg, unknown};

/// The only caller that may use `site_passkey`.
const CALLER: &str = "worker:pigeon-sites";

/// The site passkey capability.
pub struct SitePasskeys {
    /// The platform's own zone: a site's host is one label under it.
    pub zone: String,
}

fn bad(why: &str) -> Error {
    Error::RustError(why.to_string())
}

const INSTANCE_VIEWS: &[crate::instances::tools::View] = &[crate::instances::tools::View {
    area: "site",
    id: "visitors",
    title: "Visitors",
    order: 30,
    since: None,
}];

/// Site › Visitors, while the instance publishes and gates a site with visitor passkeys. Today
/// that is a site whose `auth` is `passkey`; a profile field of its own replaces it (Q4 in
/// docs/plans/console-redesign.md). It adds no instance tools: `site_passkey` is for
/// pigeon-sites alone.
pub fn instance_views(
    instance: &record::Instance,
) -> serde_json::Result<crate::instances::tools::Enabled> {
    let gated = instance
        .sites
        .iter()
        .any(|site| site.auth.as_deref() == Some("passkey"));
    Ok(crate::instances::tools::Enabled::when(
        gated && crate::instances::publishing::enabled(instance)?,
        &[],
        INSTANCE_VIEWS,
    ))
}

/// Whether a site's allowlist admits new site visitors: it lists "site". The console and the
/// MCP `users_invite` and `users_enrol` tools share this rule before creating or enrolling a
/// site user.
pub fn allows_new_visitors(config: &site_auth::Config) -> bool {
    config.allow.iter().any(|entry| entry == "site")
}

/// [`allows_new_visitors`] as a refusal, for a path about to create or enrol a site user.
pub fn admit_new_visitors(config: &site_auth::Config) -> Result<()> {
    if allows_new_visitors(config) {
        Ok(())
    } else {
        Err(bad("the site's allowlist does not admit new site visitors"))
    }
}

/// The approved and applied binding, as seen by core at ceremony time.
pub(crate) async fn approved(
    env: &worker::Env,
    zone: &str,
    host: &str,
) -> Result<(String, site_auth::Config)> {
    if !host
        .strip_suffix(&format!(".{zone}"))
        .is_some_and(record::label)
    {
        return Err(bad("`host` must be a subdomain of the platform zone"));
    }
    let instances = crate::instances::all(env).await?;
    let (instance, site) = record::site_for_host(&instances, host, zone)
        .filter(|(_, site)| site.auth.as_deref() == Some("passkey"))
        .ok_or_else(|| bad("passkey access is not enabled for this site"))?;
    if !applied(env, host).await? {
        return Err(bad("this site's hostname has not been applied"));
    }
    Ok((
        site_auth::binding(&instance.id, &site.name, host),
        site_auth::Config {
            allow: site.allow.clone(),
        },
    ))
}

pub(crate) async fn applied(env: &worker::Env, host: &str) -> Result<bool> {
    let key = crate::instances::plan::subdomain_key(host);
    Ok(directory(env, "setting.get", json!({ "key": key }))
        .await?
        .is_string())
}

impl SitePasskeys {
    /// The user an enrolment code is for, when they may register a passkey on `host`: a
    /// standard user, or a site user of that same host. Another host's site user and service
    /// users are refused.
    async fn enrolling(
        &self,
        env: &worker::Env,
        host: &str,
        scope: &str,
        code: &str,
    ) -> Result<User> {
        let user: User = serde_json::from_value(
            directory(
                env,
                "enrol.peek",
                json!({ "code": code, "site_scope": scope }),
            )
            .await?,
        )?;
        if user.kind == "standard" || user.kind == format!("site:{host}") {
            Ok(user)
        } else {
            Err(bad("this link is not for this site"))
        }
    }

    async fn run(&self, cx: &Context<'_>, args: &Value) -> Result<Value> {
        if cx.caller.is_none_or(|c| c.user.id != CALLER) {
            return Err(bad("only pigeon-sites may use site_passkey"));
        }
        let host = arg(args, "host")?;
        let (scope, config) = approved(cx.env, &self.zone, host).await?;
        if args
            .get("site_scope")
            .is_some_and(|provided| provided != &scope)
        {
            return Err(bad("the site's approved binding changed; reload the page"));
        }
        self.run_scope(cx.env, host, &scope, &config, args).await
    }

    async fn run_scope(
        &self,
        env: &worker::Env,
        host: &str,
        scope: &str,
        config: &site_auth::Config,
        args: &Value,
    ) -> Result<Value> {
        let passkeys = Passkeys {
            host: host.to_string(),
            site_name: host.to_string(),
        };
        let purpose = format!("site:{scope}");
        Ok(match arg(args, "step")? {
            "sign_in_begin" => passkeys.sign_in_begin(env, &purpose, None).await?,
            "sign_in_finish" => {
                let key = passkeys.sign_in_finish(env, &purpose, args, None).await?;
                let user: User = serde_json::from_value(
                    directory(env, "users.get", json!({ "id": key.user_id })).await?,
                )
                .map_err(|_| bad("this passkey has no user"))?;
                if !site_auth::allowed(config, host, &user.id, &user.kind)
                    || (user.kind != "standard"
                        && directory(env, "users.site_scope", json!({ "id": user.id })).await?
                            != scope)
                {
                    return Err(bad("this passkey is not allowed here"));
                }
                json!({ "user": { "id": user.id, "kind": user.kind, "name": user.name }, "site_scope": scope })
            }
            "enrol_peek" => {
                let user = self.enrolling(env, host, scope, arg(args, "code")?).await?;
                json!({ "name": user.name })
            }
            "enrol_begin" => {
                self.enrolling(env, host, scope, arg(args, "code")?).await?;
                passkeys.enrol_begin_for(env, args, Some(scope)).await?
            }
            "enrol_finish" => {
                self.enrolling(env, host, scope, arg(args, "code")?).await?;
                passkeys.enrol_finish_for(env, args, Some(scope)).await?
            }
            other => return Err(bad(&format!("no step `{other}`"))),
        })
    }
}

impl Capability for SitePasskeys {
    fn name(&self) -> &'static str {
        "site_passkeys"
    }

    fn versions(&self) -> Vec<pigeon_core::versions::Component> {
        vec![pigeon_core::versions::Component::began(
            "site_passkeys",
            pigeon_core::versions::Kind::Capability,
        )]
    }

    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            name: "site_passkey",
            description: "Passkey ceremonies for a site pigeon-sites serves: sign_in_begin, \
                          sign_in_finish (answers the user's id, kind and name), enrol_peek, \
                          enrol_begin and enrol_finish. For pigeon-sites only.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "step": { "type": "string" },
                    "host": { "type": "string", "description": "The site's host, such as notes.pigeon.dev." },
                    "site_scope": { "type": "string", "description": "The site binding from the serving Worker's approved host map." },
                    "code": { "type": "string" },
                    "challenge_id": { "type": "string" },
                    "assertion": { "type": "object", "additionalProperties": true },
                    "credential": { "type": "object", "additionalProperties": true }
                },
                "required": ["step", "host"]
            }),
        }]
    }

    fn call<'a>(&'a self, cx: &'a Context<'a>, tool: &'a str, args: &'a Value) -> Call<'a> {
        Box::pin(async move {
            match tool {
                "site_passkey" => self.run(cx, args).await,
                other => Err(unknown(other)),
            }
        })
    }
}

/// A `site.passkeys.<site>.allow` entry: a user id, or `site` for every visitor invited.
fn allow_entry(s: &str) -> bool {
    (1..=128).contains(&s.chars().count()) && !s.chars().any(|c| c.is_whitespace() || c == ',')
}

/// Site passkeys' options (docs/plans/capability-options.md): the gated sites, a map keyed by
/// site name. `record::validate` checks that a gated site is on platform subdomains alone and
/// is the instance's one site.
pub const OPTIONS: crate::console::options::Options = {
    use crate::console::options::{
        Check, Kind, On, Options, Pattern, Setting, Source, Summary, choice_from, hint, list,
    };
    Options {
        on: On::NonEmpty,
        effect: "Removes the passkey gate; the site answers every visitor again.",
        summary: &[Summary::Rows {
            path: "",
            show: "{key}",
        }],
        settings: &[Setting {
            path: "",
            label: "Gated sites",
            hint: "Only a site on platform subdomains can be gated.",
            kind: Kind::Rows {
                key: "site",
                map: true,
                max: 1,
                columns: &[
                    choice_from("site", "Site", Source::Sites),
                    hint(
                        list(
                            "allow",
                            "Who may sign in",
                            Pattern {
                                regex: "^[^\\s,]{1,128}$",
                                check: allow_entry,
                            },
                            128,
                        ),
                        "Comma-separated user ids, or site for every visitor you invite.",
                    ),
                ],
            },
            optional: false,
            shown_if: None,
        }],
        connections: &[],
        // Each gated site's hostname and its visitors, as Site › Visitors shows them.
        checks: &[Check::Each {
            id: "visitors",
            label: "Visitors of {host}",
            shown_if: None,
            list: "app_site_hosts",
            items: "hosts",
            tool: "app_site_visitors",
            keys: &["site", "host"],
        }],
        rules: &[],
        attention: None,
    }
};
