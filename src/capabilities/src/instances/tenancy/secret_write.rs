//! Reserve a source or compute slot before writing directly to a shared Secrets Store.

use pigeon_core::{Account, secrets_store::Writer, webauthn::random};
use serde::Deserialize;
use serde_json::{Value, json};
use worker::{Env, Result};

use super::{
    Active, Claim, Group, Instance, Kind, Resource, SHARED, STORE, bad, cloudflare_id, covers,
    directory, group, linked_secret_resources, success,
};

impl Group {
    pub(crate) fn checks_incumbent_secrets(&self, record: &Instance) -> bool {
        self.incumbent
            .as_ref()
            .is_some_and(|owner| owner.instance == record.id && owner.review.is_some())
    }

    pub(crate) fn has_secret_identity(
        &self,
        record: &Instance,
        store: &str,
        slot: &str,
        provider_id: &str,
    ) -> bool {
        self.store_id() == Some(store)
            && self.permits_secret(record, slot)
            && cloudflare_id(provider_id)
            && self
                .owner(&Resource::new(Kind::Secret, slot))
                .is_some_and(|claim| {
                    claim.owner == record.id && claim.provider_id.as_deref() == Some(provider_id)
                })
    }

    pub(crate) fn owns_source_slot(
        &self,
        record: &Instance,
        store: &str,
        slot: &str,
        provider_id: &str,
        worker: &str,
        settings: Option<&Value>,
    ) -> bool {
        if self.has_secret_identity(record, store, slot, provider_id) {
            return true;
        }

        // Conversion did not collect source secret IDs. Retain a pre-existing binding only
        // when the original Data Worker owns the exact slot in the same Secrets Store.
        self.store_id().is_none_or(|recorded| recorded == store)
            && cloudflare_id(provider_id)
            && self.permits_secret(record, slot)
            && self
                .owner(&Resource::new(Kind::Secret, slot))
                .is_none_or(|claim| claim.owner == record.id && claim.provider_id.is_none())
            && self.incumbent.as_ref().is_some_and(|owner| {
                owner.instance == record.id
                    && owner
                        .resources
                        .contains(&Resource::new(Kind::Worker, worker))
            })
            && settings
                .and_then(|value| value["bindings"].as_array())
                .is_some_and(|bindings| {
                    let mut named = bindings.iter().filter(|binding| binding["name"] == slot);
                    named.next().is_some_and(|binding| {
                        binding["type"] == "secrets_store_secret"
                            && binding["store_id"] == store
                            && binding["secret_name"] == slot
                    }) && named.next().is_none()
                })
    }

    pub fn begin_secret_write(
        &mut self,
        record: &Instance,
        store: &str,
        slot: &str,
        token: &str,
    ) -> std::result::Result<(bool, Option<String>), String> {
        if token.is_empty() || self.active.is_some() {
            return Err(
                "A shared account write is already active. Try again when it finishes.".into(),
            );
        }
        if !cloudflare_id(store) || self.store_id().is_some_and(|id| id != store) {
            return Err("The account's Secrets Store changed. Review the credential again.".into());
        }
        if !self.permits_secret(record, slot)
            || !linked_secret_resources(record)
                .iter()
                .any(|resource| covers(resource, slot))
        {
            return Err("The reviewed record does not own this Secrets Store slot.".into());
        }
        let strict = self.checks_incumbent_secrets(record);
        let resource = Resource::new(Kind::Secret, slot);
        let previous = match self.owner(&resource) {
            Some(claim) if claim.owner == record.id => claim.provider_id.clone(),
            Some(_) => return Err("This Secrets Store slot belongs to another instance.".into()),
            None => None,
        };
        self.advance()?;
        for (resource, owner) in [
            (resource, record.id.as_str()),
            (Resource::new(Kind::SecretsStore, STORE), SHARED),
        ] {
            if self.owner(&resource).is_none() {
                self.claims.push(Claim {
                    resource,
                    owner: owner.into(),
                    provider_id: None,
                });
            }
        }
        self.active = Some(Active {
            instance: record.id.clone(),
            token: token.into(),
        });
        if !self.record_store(&record.id, token, store) {
            return Err("The account's Secrets Store changed. Review the credential again.".into());
        }
        Ok((strict, previous))
    }

    pub fn record_secret_write(
        &mut self,
        instance: &str,
        token: &str,
        slot: &str,
        provider_id: &str,
    ) -> bool {
        if !self.active_for(instance, token) || !cloudflare_id(provider_id) {
            return false;
        }
        let resource = Resource::new(Kind::Secret, slot);
        let Some(claim) = self
            .claims
            .iter_mut()
            .find(|claim| claim.resource == resource && claim.owner == instance)
        else {
            return false;
        };
        claim.provider_id = Some(provider_id.into());
        true
    }
}

#[derive(Deserialize)]
struct Reservation {
    strict: bool,
    previous: Option<String>,
    marker: String,
}

/// An existing compute generation may be registered by metadata only after the incumbent
/// has reserved and recorded that exact object. Tenants and dedicated accounts keep their
/// existing manual registration workflow.
pub(crate) async fn require_registered_identity(
    env: &Env,
    record: &Instance,
    account: &Account,
    slot: &str,
    provider_id: &str,
) -> Result<()> {
    if let Some(group) = group(env, &account.id).await?
        && group.checks_incumbent_secrets(record)
        && !group.has_secret_identity(record, &account.secrets_store, slot, provider_id)
    {
        return Err(bad(
            "Store the compute credential in its reviewed slot first.",
        ));
    }
    Ok(())
}

pub(crate) async fn put(
    env: &Env,
    record: &Instance,
    account: &Account,
    slot: &str,
    value: &str,
    description: &str,
) -> Result<()> {
    let write = |reservation: Option<Reservation>| async move {
        let writer = Writer::open(account).await?;
        let result = async {
            let Some(reservation) = reservation.filter(|entry| entry.strict) else {
                return writer
                    .put_scoped(slot, value, description, &["workers"])
                    .await;
            };
            let comment = format!("{description} [{}]", reservation.marker);
            let secrets = writer.list().await?;
            let mut matching = secrets.iter().filter(|secret| secret.name == slot);
            match (matching.next(), matching.next()) {
                (None, None) if reservation.previous.is_none() => {
                    writer.create(slot, value, &comment, &["workers"]).await
                }
                (Some(secret), None)
                    if reservation.previous.as_deref() == Some(secret.id.as_str())
                        || (reservation.previous.is_none()
                            && secret.comment.as_deref() == Some(comment.as_str())) =>
                {
                    writer.update(&secret.id, value, &["workers"]).await?;
                    Ok(secret.id.clone())
                }
                _ => Err(bad(
                    "An existing Secrets Store slot has no matching reviewed ownership.",
                )),
            }
        }
        .await;
        writer.finish(result).await
    };
    if group(env, &account.id).await?.is_none() && !record.shared_sites {
        // Serialize with a conversion, which would otherwise change the authorization mid-write.
        return super::conversion::dedicated_write(
            env,
            &record.id,
            &account.id,
            Some(record.version),
            async { write(None).await.map(|_| ()) },
        )
        .await;
    }
    let link = crate::linked::link(env, &record.id)
        .await?
        .filter(|link| link.account_id == account.id)
        .ok_or_else(|| bad("The linked account changed. Review the credential again."))?;
    let token = random()?;
    let marker = random()?;
    let args = json!({
        "instance": record.id, "account": account.id, "version": record.version, "linked_ms": link.linked_ms,
        "store": account.secrets_store, "slot": slot, "token": token, "marker": marker,
    });
    let release = || async {
        directory(
            env,
            "cf.tenancy.finish",
            json!({"account":account.id,"token":token}),
        )
        .await
        .and_then(success)
    };
    let answer = match directory(env, "cf.tenancy.secret.begin", args.clone()).await {
        Ok(answer) => answer,
        Err(error) => {
            // The Directory may have acquired the lease before its response was lost.
            let _ = release().await;
            return Err(error);
        }
    };
    if !answer.is_object() {
        return success(answer);
    }
    let outcome = async {
        let reserved = serde_json::from_value(answer)?;
        let id = write(Some(reserved)).await?;
        let mut recorded = args;
        recorded["provider_id"] = json!(id);
        success(directory(env, "cf.tenancy.secret.record", recorded).await?)
    }
    .await;
    outcome.and(release().await)
}
