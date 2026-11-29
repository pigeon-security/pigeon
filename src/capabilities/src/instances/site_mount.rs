//! Linked custom-domain path mounts and the public dispatcher's binding map.

use serde::{Deserialize, Serialize};

use super::record::Instance;

pub const BINDING: &str = "PIGEON_MOUNTS";
pub const AUTH_ORIGIN: &str = "SITE_MOUNT_AUTH_ORIGIN";
const MODULE: &str = include_str!("site_mount.js");
const AUTH_MODULE: &str = include_str!("site_mount_auth.js");

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Mount {
    pub hostname: String,
    pub segment: String,
    pub site: String,
    pub bucket: String,
    pub jurisdiction: Option<String>,
    pub binding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
}

impl Mount {
    pub fn applied_value(&self, instance: &str) -> String {
        serde_json::json!({"instance": instance, "site": self.site, "bucket": self.bucket, "protected": self.auth.is_some()}).to_string()
    }
}

pub fn configured(instance: &Instance) -> Vec<Mount> {
    instance
        .sites
        .iter()
        .filter_map(|site| {
            site.path_mount()
                .map(|(host, segment)| (site, host, segment))
        })
        .enumerate()
        .map(|(index, (site, hostname, segment))| Mount {
            hostname: hostname.into(),
            segment: segment.into(),
            site: site.name.clone(),
            bucket: site.bucket.clone(),
            jurisdiction: site.jurisdiction.clone(),
            binding: format!("SITE_MOUNT_{index}"),
            auth: (site.auth.as_deref() == Some("passkey"))
                .then(|| format!("SITE_MOUNT_AUTH_{index}")),
        })
        .collect()
}

pub fn applied_key(hostname: &str, segment: &str) -> String {
    pigeon_core::site_publish::applied_mount_key(hostname, segment)
}

pub fn wrap(module: &str) -> String {
    // Redirect and protected origin wrappers each leave just one default export.
    format!(
        "{}\n{AUTH_MODULE}\n{MODULE}",
        module.replacen("export default {", "const mountFallback = {", 1),
    )
}
