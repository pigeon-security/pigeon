//! Deterministic Scaleway server and encrypted scratch bootstrap builders.

use crate::manifest::JobSpec;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The public repository the runner image is built from.
pub const REPO_URL: &str = "https://github.com/pigeon-security/pigeon.git";
/// The tag every pigeon ingest VM carries.
pub const TAG: &str = "pigeon-ingest";
/// The Scaleway instance type.
pub const SCW_TYPE: &str = "POP2-4C-16G";
/// The Scaleway image label. A label alone does not say which root volume type the image is
/// for, so [`scaleway_image_path`] resolves it to the local image that boots from SBS.
pub const SCW_IMAGE: &str = "ubuntu_noble";
/// The Marketplace local-image type of an image whose root volume is SBS.
pub const SCW_IMAGE_TYPE: &str = "instance_sbs";
/// The SBS root volume, made from the image at this size: Ubuntu and the container image build.
pub const SCW_BOOT_BYTES: u64 = 40_000_000_000;
/// The separate block device mounted as the ingest spool.
pub const SCW_VOLUME_BYTES: u64 = 200_000_000_000;
/// Leave headroom for the filesystem and temporary writes.
const SCW_SPOOL_BYTES: u64 = 160_000_000_000;
/// The longest VM name pigeon asks for.
const NAME_MAX: usize = 63;

/// The Scaleway zone for a region: `fr-par` is `fr-par-1`.
pub fn zone(region: &str) -> String {
    format!("{region}-1")
}

/// A valid VM name for a run: `pigeon-ingest-{run}`, at most 63 characters of `a-z0-9-`,
/// not ending in `-`.
pub fn vm_name(run: &str) -> String {
    let mut s: String = format!("pigeon-ingest-{run}")
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.truncate(NAME_MAX);
    while s.ends_with('-') {
        s.pop();
    }
    s
}

/// The Scaleway bootstrap mounts the extra device before installing or running the container.
pub fn scaleway_cloud_init(
    job: &JobSpec,
    scratch_volume: &str,
    source_keys: &str,
    dest_keys: &str,
) -> String {
    scaleway_bootstrap(
        job,
        scratch_volume,
        "SOURCE_KEYS",
        source_keys,
        "DEST_KEYS",
        dest_keys,
    )
}

/// Bootstrap a scoped Scaleway runner with only its signed Data Worker grant.
pub fn scaleway_managed_cloud_init(
    job: &JobSpec,
    scratch_volume: &str,
    source_keys: &str,
    destination_json: &str,
) -> String {
    scaleway_bootstrap(
        job,
        scratch_volume,
        "SOURCE_KEYS",
        source_keys,
        "INGEST_DESTINATION",
        destination_json,
    )
}

pub fn owned_bootstrap(
    job: &JobSpec,
    scratch_volume: &str,
    source_json: &str,
    destination_json: &str,
) -> String {
    scaleway_bootstrap(
        job,
        scratch_volume,
        crate::source_credentials::RUN_ENV,
        source_json,
        "INGEST_DESTINATION",
        destination_json,
    )
}

fn scaleway_bootstrap(
    job: &JobSpec,
    scratch_volume: &str,
    source_variable: &str,
    source_keys: &str,
    destination_variable: &str,
    destination: &str,
) -> String {
    let one_line = |s: &str| s.replace(['\n', '\r'], "");
    let job_json = serde_json::to_string(job).unwrap_or_default();
    let mounts = include_str!("scaleway-spool.sh");
    let commit = &job.commit;
    format!(
        "#!/bin/bash\n\
         set -euo pipefail\n\
         umask 077\n\
         {mounts}\n\
         trap close_spool EXIT\n\
         export DEBIAN_FRONTEND=noninteractive\n\
         apt-get update -y\n\
         apt-get install -y docker.io cryptsetup-bin\n\
         mount_spool '{scratch_volume}' {SCW_VOLUME_BYTES}\n\
         mountpoint -q /spool\n\
         systemctl start docker\n\
         cat > /root/ingest.env <<'PIGEON_ENV_END'\n\
         INGEST_JOB={job_json}\n\
         {source_variable}={source}\n\
         {destination_variable}={dest}\n\
         SPOOL_DIR=/spool\n\
         SPOOL_BYTES={SCW_SPOOL_BYTES}\n\
         PIGEON_ENV_END\n\
         docker build -f src/ingest-runner/Dockerfile --build-arg PIGEON_COMMIT={commit} -t pigeon-ingest-runner {REPO_URL}#{commit}\n\
         docker run --rm --env-file /root/ingest.env -v /spool:/spool pigeon-ingest-runner\n",
        source = one_line(source_keys),
        dest = one_line(destination),
    )
}

/// A stable provider tag for reconciliation after an interrupted create request.
pub fn scaleway_run_tag(run: &str) -> String {
    let digest = Sha256::digest(run.as_bytes());
    let tag: String = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("pigeon-ingest-{tag}")
}

/// Names are tied to the run tag so a later cleanup can recover an omitted block ID.
pub fn scaleway_volume_names(run: &str) -> [String; 2] {
    let tag = scaleway_run_tag(run);
    [format!("{tag}-boot"), format!("{tag}-scratch")]
}

/// The Block Storage `POST .../volumes` body of the empty scratch volume. The Instance API
/// cannot create an empty SBS volume inline, so it is made first and attached by ID. Its name
/// and tags are the ones cleanup and recovery look up.
pub fn scaleway_scratch_volume_body(job: &JobSpec, project: &str) -> Value {
    let [_, scratch] = scaleway_volume_names(&job.run);
    json!({
        "name": scratch,
        "project_id": project,
        "from_empty": { "size": SCW_VOLUME_BYTES },
        "tags": [TAG, scaleway_run_tag(&job.run)],
    })
}

/// The Scaleway `POST .../servers` body. The root volume is made from `image` (an
/// `instance_sbs` local image ID) at [`SCW_BOOT_BYTES`]; it takes no name. The scratch
/// volume, already made through the Block Storage API, is attached by its ID.
pub fn scaleway_server_body(job: &JobSpec, project: &str, image: &str, scratch: &str) -> Value {
    json!({
        "name": vm_name(&job.run),
        "commercial_type": SCW_TYPE,
        "image": image,
        "project": project,
        "tags": [TAG, scaleway_run_tag(&job.run)],
        "dynamic_ip_required": true,
        "volumes": {
            "0": { "size": SCW_BOOT_BYTES, "volume_type": "sbs_volume" },
            "1": { "id": scratch, "volume_type": "sbs_volume" },
        },
    })
}

/// The Marketplace lookup of [`SCW_IMAGE`]'s SBS-root local images in `zone`.
pub fn scaleway_image_path(zone: &str) -> String {
    format!(
        "/marketplace/v2/local-images?image_label={SCW_IMAGE}&zone={zone}&type={SCW_IMAGE_TYPE}&page_size=100"
    )
}

/// From a [`scaleway_image_path`] answer, the local image ID that boots [`SCW_TYPE`] from an
/// SBS root in `zone`.
pub fn scaleway_local_image(answer: &Value, zone: &str) -> Option<String> {
    answer["local_images"]
        .as_array()?
        .iter()
        .filter(|image| {
            image["label"] == SCW_IMAGE
                && image["zone"] == zone
                && image["type"] == SCW_IMAGE_TYPE
                && image["compatible_commercial_types"]
                    .as_array()
                    .is_some_and(|types| types.iter().any(|t| t == SCW_TYPE))
        })
        .find_map(|image| image["id"].as_str().filter(|id| valid_project(id)))
        .map(str::to_string)
}

/// The path of the Block Storage volumes in `zone`.
pub fn scaleway_volumes_path(zone: &str) -> String {
    format!("/block/v1/zones/{zone}/volumes")
}

/// What one Block Storage volume answer must show to be the run's empty scratch volume.
pub fn scaleway_scratch_volume_id(
    volume: &Value,
    job: &JobSpec,
    project: &str,
    zone: &str,
) -> Option<String> {
    let [_, name] = scaleway_volume_names(&job.run);
    let ok = volume["name"] == name.as_str()
        && volume["project_id"] == project
        && volume["zone"] == zone
        && volume["size"] == SCW_VOLUME_BYTES;
    ok.then(|| volume["id"].as_str().filter(|id| valid_project(id)))
        .flatten()
        .map(str::to_string)
}

/// The path of Scaleway's servers in `zone`.
pub fn scaleway_servers_path(zone: &str) -> String {
    format!("/instance/v1/zones/{zone}/servers")
}

/// The path of a Scaleway server's cloud-init user data. Send it with `PATCH` and
/// `Content-Type: text/plain`; the body is the user data itself.
pub fn scaleway_user_data_path(zone: &str, server: &str) -> String {
    format!(
        "{}/{server}/user_data/cloud-init",
        scaleway_servers_path(zone)
    )
}

/// The path of a Scaleway server's actions, for `POST`.
pub fn scaleway_action_path(zone: &str, server: &str) -> String {
    format!("{}/{server}/action", scaleway_servers_path(zone))
}

/// The body that powers a Scaleway server on.
pub fn scaleway_poweron() -> Value {
    json!({ "action": "poweron" })
}

/// Release the compute allocation of a running or in-place stopped Instance.
pub fn scaleway_poweroff() -> Value {
    json!({ "action": "poweroff" })
}

/// The action that terminates a running Scaleway server. Block volumes are deleted separately.
pub fn scaleway_terminate() -> Value {
    json!({ "action": "terminate" })
}

/// Splits Scaleway's `PROJECT_ID:SECRET_KEY` secret. The error never holds the value.
pub fn scaleway_parts(value: &str) -> Result<(String, String), String> {
    match value.trim().split_once(':') {
        Some((p, s)) if !p.trim().is_empty() && !s.trim().is_empty() => {
            Ok((p.trim().into(), s.trim().into()))
        }
        _ => Err("expected `PROJECT_ID:SECRET_KEY`".into()),
    }
}

/// Signed instance-to-Data Worker compute commands use this one fixed route.
pub const BROKER_PATH: &str = "/ingest/scaleway/compute";

/// A non-secret pointer to an immutable credential generation in the linked account.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputePin {
    pub project: String,
    pub generation: String,
}

impl ComputePin {
    pub fn binding(&self, instance: &str) -> Option<String> {
        if !valid_project(&self.project)
            || self.generation.len() != 24
            || !self
                .generation
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return None;
        }
        let scope = Sha256::digest(format!("{instance}:{}", self.project).as_bytes());
        let scope: String = scope[..12]
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        Some(format!(
            "SCW_COMPUTE_{scope}_{}",
            self.generation.to_ascii_uppercase()
        ))
    }
}

pub fn valid_project(project: &str) -> bool {
    project.len() == 36
        && project.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn valid_region(region: &str) -> bool {
    matches!(region, "fr-par" | "nl-ams" | "pl-waw")
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "operation", deny_unknown_fields)]
pub enum ComputeCommand {
    Check { pin: ComputePin, region: String },
    Launch { launch: Box<BrokerLaunch> },
    Status { run: String },
    Cleanup { run: String, absent_after_ms: i64 },
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerLaunch {
    pub pin: ComputePin,
    pub region: String,
    pub job: JobSpec,
    pub deadline_ms: i64,
    pub source: crate::source_credentials::RunnerSource,
    pub destination: crate::managed_destination::Destination,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRun {
    pub run: String,
    pub pin: ComputePin,
    pub region: String,
    pub deadline_ms: i64,
    pub server: Option<String>,
    pub volumes: Vec<String>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerStatus {
    pub run: String,
    pub server: Option<String>,
    pub state: Option<String>,
    pub volumes: Vec<String>,
    pub gone: bool,
}

pub fn broker_run_key(run: &str) -> String {
    format!("internal/scaleway/{run}.json")
}
