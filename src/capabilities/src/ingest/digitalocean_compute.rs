//! Passkey registration of immutable compute generations in an instance's Secrets Store.
use crate::digitalocean::compute::Broker;
use pigeon_cloud::digitalocean_compute::Pin;
use pigeon_core::secrets_store::Writer;
use serde_json::{Value, json};
use worker::{Env, Result};

use super::probe::{self, Check, Status};
use super::{arg, bad, connections, setting};
use crate::{
    Context,
    console::write::Write,
    instances::{self, record::Instance},
    users::directory,
};

pub const SET: &str = "data-ingest-digitalocean-compute-register";
/// Stores a compute credential in the next slot of the linked Secrets Store, then registers it,
/// under one passkey: the person never opens the Cloudflare dashboard.
pub const STORE: &str = "data-ingest-digitalocean-compute-store";
pub(crate) const ACTIVE_TTL_MS: i64 = 100 * 365 * 86_400_000;

pub(crate) const MAX_GENERATIONS: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Registry {
    pub account: String,
    pub store: String,
    pub pins: Vec<Registered>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Registered {
    pub pin: Pin,
    pub fingerprint: String,
}

impl Registry {
    pub fn active(&self, team: &str) -> Option<&Pin> {
        self.pins
            .iter()
            .rev()
            .find(|entry| entry.pin.team == team)
            .map(|entry| &entry.pin)
    }
    pub fn bind(&self, metadata: &mut Value, instance: &str) -> Result<()> {
        let bindings = metadata["bindings"]
            .as_array_mut()
            .ok_or_else(|| bad("missing Data Worker bindings"))?;
        for entry in &self.pins {
            let slot = entry
                .pin
                .binding(instance)
                .ok_or_else(|| bad("invalid stored DigitalOcean credential pin"))?;
            bindings.push(json!({
                "type": "secrets_store_secret", "name": slot, "store_id": self.store, "secret_name": slot,
            }));
        }
        Ok(())
    }
}

pub(crate) fn registry_key(instance: &str) -> String {
    format!("digitalocean-compute:{instance}")
}

pub(crate) async fn registry(env: &Env, instance: &str) -> Result<Option<Registry>> {
    let value = setting(env, &registry_key(instance)).await?;
    Ok(value.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub(crate) async fn active(env: &Env, instance: &str, team: &str) -> Result<Option<Pin>> {
    Ok(registry(env, instance)
        .await?
        .and_then(|registry| registry.active(team).cloned()))
}

pub(crate) fn team_scope<'r>(record: &'r Instance, name: &str) -> Result<(&'r str, &'r str)> {
    if crate::catalogue::is_home(record) || crate::data_store::inline(record) {
        return Err(bad(
            "DigitalOcean compute credentials need a linked standalone Data instance",
        ));
    }
    let connections::Binding::DigitalOcean(scope) = connections::binding(record, name)? else {
        return Err(bad(
            "the approved connection is not a DigitalOcean Spaces source",
        ));
    };
    let team = crate::digitalocean::team(record)
        .ok_or_else(|| bad("select the approved DigitalOcean team first"))?;
    Ok((team, &scope.region))
}

async fn checked(env: &Env, target: &Value) -> Result<Instance> {
    let instance = arg(target, "instance")?;
    let name = arg(target, "name")?;
    let record = instances::one(env, instance)
        .await?
        .filter(|r| Some(r.version) == target["version"].as_u64())
        .ok_or_else(|| bad("the approved instance changed"))?;
    let (team, _) = team_scope(&record, name)?;
    let previous = active(env, instance, team).await?;
    if previous.as_ref().map(|pin| pin.generation.as_str()) != target["generation"].as_str() {
        return Err(bad("the DigitalOcean compute generation changed"));
    }
    Ok(record)
}

pub(crate) fn next_pin(instance: &str, team: &str, previous: Option<&str>) -> Pin {
    use sha2::{Digest, Sha256};
    let generation = pigeon_core::sign::hex(&Sha256::digest(
        format!(
            "pigeon-digitalocean-compute-v1:{instance}:{team}:{}",
            previous.unwrap_or_default()
        )
        .as_bytes(),
    ))[..24]
        .to_string();
    Pin {
        team: team.into(),
        generation,
    }
}

async fn registration_account(cx: &Context<'_>, record: &Instance) -> Result<pigeon_core::Account> {
    let host = cx.env.var("PLATFORM_HOST")?.to_string();
    let mut account =
        crate::linked::account_for_capability(cx.env, &host, &record.id, "secrets").await?;
    if super::linked_id(record).as_deref() != Some(account.id.as_str()) {
        return Err(bad("the linked account differs from the approved instance"));
    }
    account.secrets_store = crate::secrets::linked_store(&account)
        .await?
        .ok_or_else(|| bad("create a Secrets Store in the linked account first"))?;
    if let Some(previous) = registry(cx.env, &record.id).await? {
        if previous.account != account.id || previous.store != account.secrets_store {
            return Err(bad("the approved compute Secrets Store has changed"));
        }
        if previous.pins.len() >= MAX_GENERATIONS {
            return Err(bad("the compute credential history has reached its limit"));
        }
    }
    Ok(account)
}

pub(crate) async fn verify_registry(
    account: &pigeon_core::Account,
    instance: &str,
    registry: &Registry,
) -> Result<()> {
    if account.id != registry.account {
        return Err(bad(
            "the DigitalOcean compute Secrets Store account changed",
        ));
    }
    let mut account = account.clone();
    account.secrets_store.clone_from(&registry.store);
    let writer = Writer::open(&account).await?;
    let listed = writer.list().await;
    let listed = writer.finish(listed).await?;
    for entry in &registry.pins {
        let slot = entry
            .pin
            .binding(instance)
            .ok_or_else(|| bad("invalid stored DigitalOcean compute credential"))?;
        if !listed.iter().any(|secret| {
            secret.name == slot
                && super::scaleway_compute::metadata_fingerprint(secret).as_deref()
                    == Some(entry.fingerprint.as_str())
        }) {
            return Err(bad(
                "a registered DigitalOcean compute slot changed. Keep earlier generations for their run cleanup.",
            ));
        }
    }
    Ok(())
}

async fn fingerprint(
    account: &pigeon_core::Account,
    slot: &str,
    check: Option<(&Env, &Instance)>,
) -> Result<String> {
    let writer = Writer::open(account).await?;
    let listed = writer.list().await;
    let secret = writer
        .finish(listed)
        .await?
        .into_iter()
        .find(|secret| secret.name == slot)
        .ok_or_else(|| bad("add the requested credential to the linked Secrets Store first"))?;
    if let Some((env, record)) = check {
        crate::instances::tenancy::secret_write::require_registered_identity(
            env, record, account, slot, &secret.id,
        )
        .await?;
    }
    super::scaleway_compute::metadata_fingerprint(&secret)
        .ok_or_else(|| bad("the linked Secrets Store did not report the credential generation"))
}

async fn reviewed(
    cx: &Context<'_>,
    record: &Instance,
    target: &Value,
) -> Result<(pigeon_core::Account, Registered)> {
    let (team, _) = team_scope(record, arg(target, "name")?)?;
    let pin = next_pin(&record.id, team, target["generation"].as_str());
    let slot = pin
        .binding(&record.id)
        .ok_or_else(|| bad("invalid DigitalOcean team credential"))?;
    crate::instances::tenancy::require_secret(cx.env, record, &slot).await?;
    let account = registration_account(cx, record).await?;
    let fingerprint = fingerprint(&account, &slot, Some((cx.env, record))).await?;
    if target["fingerprint"].as_str() != Some(&fingerprint) {
        return Err(bad(
            "the linked secret fingerprint changed. Review the credential again",
        ));
    }
    Ok((account, Registered { pin, fingerprint }))
}

pub(super) async fn check_write(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = checked(cx.env, &w.target).await?;
    let (_, registered) = reviewed(cx, &record, &w.target).await?;
    Ok(
        json!({"team": registered.pin.team, "generation": registered.pin.generation, "retains_prior_generations": true}),
    )
}

pub(super) async fn save(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = checked(cx.env, &w.target).await?;
    let (account, registered) = reviewed(cx, &record, &w.target).await?;
    let updated = directory(
        cx.env,
        "digitalocean.compute.activate",
        json!({
            "target": w.target, "registered": registered, "account": account.id, "store": account.secrets_store,
        }),
    )
    .await?;
    if updated != true {
        return Err(bad(
            "the approved record or active credential changed; review the registration again",
        ));
    }
    Ok(
        json!({"instance": record.id, "team": registered.pin.team, "generation": registered.pin.generation,
        "registered": true, "provisioning_required": true}),
    )
}

pub(super) async fn preview(
    cx: &Context<'_>,
    record: &Instance,
    name: &str,
    verify: bool,
) -> Result<Value> {
    let (team, _) = team_scope(record, name)?;
    let previous = active(cx.env, &record.id, team).await?;
    let pin = next_pin(
        &record.id,
        team,
        previous.as_ref().map(|pin| pin.generation.as_str()),
    );
    let slot = pin
        .binding(&record.id)
        .ok_or_else(|| bad("invalid DigitalOcean team credential"))?;
    let credential_fingerprint = if verify {
        let account = registration_account(cx, record).await?;
        Some(fingerprint(&account, &slot, None).await?)
    } else {
        None
    };
    Ok(
        json!({"generation": previous.map(|pin| pin.generation), "slot": slot, "team": team, "fingerprint": credential_fingerprint}),
    )
}

pub(super) async fn ready(env: &Env, record: &Instance, region: &str) -> Result<Broker> {
    let team = crate::digitalocean::team(record)
        .ok_or_else(|| bad("select the approved DigitalOcean team first"))?;
    let missing =
        || bad("Register a linked DigitalOcean compute key and apply the Data Worker plan.");
    let registry = registry(env, &record.id).await?.ok_or_else(missing)?;
    let pin = registry.active(team).cloned().ok_or_else(missing)?;
    let host = env.var("PLATFORM_HOST")?.to_string();
    let account =
        crate::linked::account_for_bound(env, &host, &record.id, &registry.account).await?;
    verify_registry(&account, &record.id, &registry).await?;
    Broker::check(env, record, pin, region).await
}

/// The checks of a compute token a store write carries, each a card's check (A3): its format
/// (printable, at most 4 KiB), DigitalOcean's own account answer for the approved `team`, and
/// the slot it goes in (the instance's own, in a linked Secrets Store the link may write).
async fn store_checks(
    cx: &Context<'_>,
    record: &Instance,
    team: &str,
    w: &Write<'_>,
) -> Result<Vec<Check>> {
    let value = w.change["value"].as_str().unwrap_or_default();
    let format = probe::token(value, 4096, Some("dop_v1_"));
    if format.status == Status::Fail {
        return Ok(vec![format]);
    }
    let account = probe::digitalocean_token(value, team).await;
    let pin = next_pin(&record.id, team, w.target["generation"].as_str());
    let slot = pin
        .binding(&record.id)
        .ok_or_else(|| bad("invalid DigitalOcean compute scope"))?;
    let ready = async {
        crate::instances::tenancy::require_secret(cx.env, record, &slot).await?;
        registration_account(cx, record).await.map(|_| ())
    }
    .await;
    Ok(vec![format, account, probe::linked_slot(&slot, ready)])
}

/// `write_probe` of the store write: [`store_checks`], and the target's own check first.
pub(super) async fn store_probe(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let found = async {
        let record = checked(cx.env, &w.target).await?;
        let team = team_scope(&record, arg(&w.target, "name")?)?.0.to_string();
        Ok::<_, worker::Error>((record, team))
    }
    .await;
    let (record, team) = match found {
        Ok(found) => found,
        Err(e) => {
            return Ok(probe::answer(vec![Check::new(
                "connection",
                "Connection",
                Status::Fail,
                e.to_string(),
            )]));
        }
    };
    Ok(probe::answer(store_checks(cx, &record, &team, w).await?))
}

/// `write_probe` of the register write: the secret already in its slot, read back.
pub(super) async fn register_probe(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let found = async {
        let record = checked(cx.env, &w.target).await?;
        reviewed(cx, &record, &w.target).await
    }
    .await;
    Ok(probe::answer(vec![match found {
        Ok((_, registered)) => Check::new(
            "slot",
            "Secret in its slot",
            Status::Ok,
            format!(
                "The linked Secrets Store holds generation {} for team {}.",
                registered.pin.generation, registered.pin.team
            ),
        ),
        Err(e) => Check::new("slot", "Secret in its slot", Status::Fail, e.to_string()),
    }]))
}

pub(super) async fn store_check(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = checked(cx.env, &w.target).await?;
    let (team, _) = team_scope(&record, arg(&w.target, "name")?)?;
    let pin = next_pin(&record.id, team, w.target["generation"].as_str());
    let slot = pin
        .binding(&record.id)
        .ok_or_else(|| bad("invalid DigitalOcean compute scope"))?;
    crate::instances::tenancy::require_secret(cx.env, &record, &slot).await?;
    registration_account(cx, &record).await?;
    Ok(
        json!({"team": team, "slot": slot, "generation": pin.generation, "stores_in": "the linked account's Secrets Store"}),
    )
}

/// Writes the credential to the next slot (creating it, or replacing a value nothing has
/// registered yet), reads its fingerprint back, and registers that generation. Refused first
/// by any failed [`store_checks`].
pub(super) async fn store(cx: &Context<'_>, w: &Write<'_>) -> Result<Value> {
    let record = checked(cx.env, &w.target).await?;
    let (team, _) = team_scope(&record, arg(&w.target, "name")?)?;
    probe::refuse(&store_checks(cx, &record, team, w).await?)?;
    let value = arg(&w.change, "value")?;
    let pin = next_pin(&record.id, team, w.target["generation"].as_str());
    let slot = pin
        .binding(&record.id)
        .ok_or_else(|| bad("invalid DigitalOcean compute scope"))?;
    crate::instances::tenancy::require_secret(cx.env, &record, &slot).await?;
    let account = registration_account(cx, &record).await?;
    crate::instances::tenancy::secret_write::put(
        cx.env,
        &record,
        &account,
        &slot,
        value,
        "pigeon DigitalOcean compute credential",
    )
    .await?;
    let fingerprint = fingerprint(&account, &slot, None).await?;
    let mut target = w.target.clone();
    target["fingerprint"] = json!(fingerprint);
    let registered = Registered { pin, fingerprint };
    let updated = directory(
        cx.env,
        "digitalocean.compute.activate",
        json!({
            "target": target, "registered": registered, "account": account.id, "store": account.secrets_store,
        }),
    )
    .await?;
    if updated != true {
        return Err(bad(
            "the approved record or active credential changed; review the credential again",
        ));
    }
    Ok(
        json!({"instance": record.id, "slot": slot, "generation": registered.pin.generation,
        "registered": true, "provisioning_required": true}),
    )
}
