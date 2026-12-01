//! Instance-approved Scaleway Object Storage and compute identities for Data Ingest.
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data_read::{Account, Mode};
use crate::instances::record::{CapabilitySettings, Instance};

use super::{NAME, bucket_ok};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub project: String,
    pub region: String,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
}

impl Source {
    pub fn validate(&self) -> Result<(), String> {
        if !super::net::scw_uuid(&self.project) {
            return Err("Scaleway ingest needs a valid project UUID.".into());
        }
        if !matches!(self.region.as_str(), "fr-par" | "nl-ams" | "pl-waw") {
            return Err(
                "Scaleway ingest needs an approved region (fr-par, nl-ams or pl-waw).".into(),
            );
        }
        if !bucket_ok(&self.bucket) || !valid_prefix(&self.prefix) {
            return Err("Scaleway ingest needs a valid bucket and prefix.".into());
        }
        Ok(())
    }

    pub fn account(&self, instance: &str) -> Account {
        let mut account = Account::scaleway(&format!("data-{}", slug(instance)), &self.region);
        account.mode = Mode::ReadOnly;
        account.buckets = vec![self.bucket.clone()];
        account
    }

    pub fn prefix<'a>(&'a self, args: &'a Value) -> Result<&'a str, String> {
        self.validate()?;
        if args
            .get("bucket")
            .is_some_and(|v| v.as_str() != Some(&self.bucket))
        {
            return Err("The Scaleway source bucket is fixed by its approved binding.".into());
        }
        match args.get("prefix") {
            None => Ok(&self.prefix),
            Some(prefix) => prefix
                .as_str()
                .filter(|prefix| valid_prefix(prefix) && prefix.starts_with(&self.prefix))
                .ok_or_else(|| "The Scaleway prefix must stay within the approved source.".into()),
        }
    }
}

impl Source {
    /// The run's S3 source for `instance`, narrowed to `narrowed_prefix` within the approved
    /// one: the same source a Scaleway Instance run reads (`hosts::job_spec`).
    pub fn bind(
        &self,
        instance: &str,
        narrowed_prefix: Option<&str>,
    ) -> Result<pigeon_ingest::manifest::SourceSpec, String> {
        self.validate()?;
        let prefix = narrowed_prefix.unwrap_or(&self.prefix);
        if !valid_prefix(prefix) || !prefix.starts_with(&self.prefix) {
            return Err("The Scaleway prefix must stay within the approved source.".into());
        }
        let account = self.account(instance);
        Ok(pigeon_ingest::manifest::SourceSpec::S3 {
            account: account.id(),
            endpoint: account.endpoint,
            region: account.region,
            bucket: self.bucket.clone(),
            prefix: prefix.into(),
        })
    }
}

/// Where a run executes, from `data_ingest_plan`'s `host` (docs/plans/scaleway-on-container.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunHost {
    /// A Scaleway Instance in the bucket's region: the default for a Scaleway connection.
    Instance,
    /// The instance's Cloudflare Container, reading Scaleway over the internet.
    Container,
}

/// The `host` argument for a plan whose named connection is from `provider` (None: no named
/// connection). Only a Scaleway connection takes it; it defaults to the Scaleway Instance.
pub fn host_arg(provider: Option<&str>, args: &Value) -> Result<RunHost, String> {
    let host = match args.get("host") {
        None | Some(Value::Null) => return Ok(RunHost::Instance),
        Some(host) => host.as_str(),
    };
    if provider != Some("scaleway") {
        return Err("host is for named Scaleway connections only.".into());
    }
    match host {
        Some("scaleway") => Ok(RunHost::Instance),
        Some("cloudflare") => Ok(RunHost::Container),
        _ => Err("host must be \"scaleway\" (a Scaleway Instance) or \"cloudflare\" (a Cloudflare Container).".into()),
    }
}

/// [`host_arg`] for `record`: a shared account tenant has no Container runtime, so its Scaleway
/// connections run on a Scaleway Instance only (docs/plans/shared-tenant-scaleway.md).
pub fn record_host(
    record: &Instance,
    provider: Option<&str>,
    args: &Value,
) -> Result<RunHost, String> {
    match host_arg(provider, args)? {
        RunHost::Container if record.shared_sites => Err(
            "A shared account tenant runs Scaleway ingest on a Scaleway Instance only (host \"scaleway\")."
                .into(),
        ),
        host => Ok(host),
    }
}

fn valid_prefix(prefix: &str) -> bool {
    prefix.len() <= 1024 && !prefix.chars().any(char::is_control)
}

fn slug(instance: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized: String = instance
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if normalized == instance && normalized.len() <= 24 {
        return normalized;
    }
    let digest = pigeon_core::sign::hex(&Sha256::digest(instance.as_bytes()));
    digest[..24].to_string()
}

pub fn source_slot(instance: &str) -> String {
    format!(
        "INGEST_SCALEWAY_SOURCE_{}",
        slug(instance).to_ascii_uppercase().replace('-', "_")
    )
}

pub fn compute_slot(instance: &str) -> String {
    format!(
        "INGEST_SCALEWAY_COMPUTE_{}",
        slug(instance).to_ascii_uppercase().replace('-', "_")
    )
}

pub fn binding(record: &Instance) -> Option<&Source> {
    record.capabilities.get(NAME)?.scaleway.as_ref()
}

/// What is wrong with Data Ingest's single Scaleway source, if it has one. On any other
/// capability the field is the placement check's (`console::options::misplaced`).
pub fn field_problems(config: &CapabilitySettings) -> Option<String> {
    config.scaleway.as_ref()?.validate().err()
}
